//! Reads the invoices from Paperless. It only ever sends GET requests.

use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use serde::Deserialize;
use spenben_core::invoices::{self, Document};
use spenben_core::Dirs;
use std::time::Duration;

const PAGE_SIZE: usize = 50;
const MAX_PAGE_BYTES: u64 = 100 * 1024 * 1024;
const FETCH_EVERY: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Paperless {
    /// Without a slash at the end.
    pub url: String,
    token: String,
    /// Only documents with this tag are read.
    pub tag: String,
    /// Only documents from this day on.
    from: Option<NaiveDate>,
}

#[derive(Deserialize)]
struct Page {
    next: Option<String>,
    results: Vec<PaperlessDocument>,
}

#[derive(Deserialize)]
struct PaperlessDocument {
    id: u64,
    title: String,
    created: String,
    #[serde(default)]
    content: Option<String>,
}

impl Paperless {
    /// `None` if no address is set.
    pub fn from_env() -> Result<Option<Paperless>> {
        // Docker Compose passes unset variables on as empty ones.
        let var = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(url) = var("PAPERLESS_URL") else {
            return Ok(None);
        };
        if !url.starts_with("https://") && !url.starts_with("http://") {
            bail!("PAPERLESS_URL must start with https:// or http://");
        }
        Ok(Some(Paperless {
            url: url.trim_end_matches('/').to_string(),
            token: var("PAPERLESS_TOKEN").context("PAPERLESS_URL also needs PAPERLESS_TOKEN")?,
            tag: var("PAPERLESS_TAG").unwrap_or_else(|| "spending".into()),
            from: var("PAPERLESS_FROM")
                .map(|day| day.parse().context("PAPERLESS_FROM must be YYYY-MM-DD"))
                .transpose()?,
        }))
    }

    /// The document's page in Paperless.
    pub fn document_link(&self, id: u64) -> String {
        format!("{}/documents/{id}", self.url)
    }

    fn documents(&self) -> Result<Vec<Document>> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            // A redirect could carry the token to another address.
            .max_redirects(0)
            .build()
            .into();
        let mut documents = Vec::new();
        for page in 1.. {
            let mut request = agent
                .get(format!("{}/api/documents/", self.url))
                .header("Authorization", format!("Token {}", self.token))
                .header("Accept", "application/json")
                .query("tags__name__iexact", &self.tag)
                .query("fields", "id,title,created,content")
                .query("ordering", "id")
                .query("page_size", PAGE_SIZE.to_string())
                .query("page", page.to_string());
            if let Some(from) = self.from {
                request = request.query("created__date__gte", from.to_string());
            }
            let mut response = request.call().context("Asking Paperless for documents")?;
            if response.status() != 200 {
                bail!("Paperless answered {}", response.status());
            }
            let page: Page = response
                .body_mut()
                .with_config()
                .limit(MAX_PAGE_BYTES)
                .read_json()
                .context("Reading the answer of Paperless")?;
            for document in page.results {
                // Older versions send a time as well.
                let day = document.created.get(..10).unwrap_or(&document.created);
                documents.push(Document {
                    id: document.id,
                    date: day
                        .parse()
                        .with_context(|| format!("Date of document {}", document.id))?,
                    title: document.title,
                    text: document.content.unwrap_or_default(),
                });
            }
            if page.next.is_none() {
                break;
            }
        }
        Ok(documents)
    }

    /// Replaces the stored documents and returns their number.
    pub fn fetch(&self, dirs: &Dirs) -> Result<usize> {
        let documents = self.documents()?;
        invoices::store_documents(dirs, &documents)?;
        Ok(documents.len())
    }

    /// Fetches now and then every hour; never returns.
    pub fn keep_fetching(&self, dirs: &Dirs) {
        loop {
            match self.fetch(dirs) {
                Ok(count) => println!("Paperless: {count} documents tagged '{}'", self.tag),
                Err(e) => eprintln!("Paperless: {e:#}"),
            }
            std::thread::sleep(FETCH_EVERY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Answers one request after the other and returns what was asked.
    fn answer(answers: Vec<String>) -> (Paperless, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let paperless = Paperless {
            url: format!("http://{}", listener.local_addr().unwrap()),
            token: "secret".into(),
            tag: "spending".into(),
            from: NaiveDate::from_ymd_opt(2026, 1, 1),
        };
        let asked = std::thread::spawn(move || {
            answers
                .into_iter()
                .map(|answer| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0; 1024];
                    while !request.ends_with(b"\r\n\r\n") {
                        let n = stream.read(&mut buffer).unwrap();
                        request.extend_from_slice(&buffer[..n]);
                    }
                    stream.write_all(answer.as_bytes()).unwrap();
                    String::from_utf8(request).unwrap()
                })
                .collect()
        });
        (paperless, asked)
    }

    fn ok(json: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        )
    }

    #[test]
    fn reads_all_pages_of_tagged_documents() {
        let (paperless, asked) = answer(vec![
            ok(
                r#"{"next": "http://elsewhere/", "results": [{"id": 1, "title": "Lampe", "created": "2026-03-01", "content": "Summe 5,00"}]}"#,
            ),
            ok(
                r#"{"next": null, "results": [{"id": 2, "title": "Tee", "created": "2026-03-02T00:00:00+01:00", "content": null}]}"#,
            ),
        ]);
        let documents = paperless.documents().unwrap();
        let found: Vec<_> = documents
            .iter()
            .map(|d| (d.id, d.date.to_string(), d.text.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (1, "2026-03-01".to_string(), "Summe 5,00"),
                (2, "2026-03-02".to_string(), "")
            ]
        );
        let asked = asked.join().unwrap();
        assert!(asked[0].starts_with("GET /api/documents/?"));
        for wanted in [
            "tags__name__iexact=spending",
            "created__date__gte=2026-01-01",
            "&page=1&",
        ] {
            assert!(asked[0].contains(wanted), "{wanted} in {}", asked[0]);
        }
        assert!(asked[0].contains("Token secret"));
        assert!(asked[1].contains("&page=2&"));
    }

    #[test]
    fn keeps_the_token_from_other_addresses() {
        let (paperless, asked) = answer(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .into(),
        ]);
        let error = format!("{:#}", paperless.documents().unwrap_err());
        assert!(!error.contains("127.0.0.1:1/"), "followed: {error}");
        assert!(!error.contains("secret"));
        asked.join().unwrap();
    }
}
