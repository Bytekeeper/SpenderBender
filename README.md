# SpenderBender
Small CLI application to categorize and summarize spending and revenues

Most of these personal finance/budgeting applications have one big problem (for me): 
* They require you to import balance statements, and either map expenses to categories beforehand or manually afterwards.
* What if I there was a problem with an import? 
* What if I later want to reassign categories, or rename them?

My solution: Don't import into a custom format! Instead, just always parse the source! Why?
  * Custom format means custom fiddling, what if the app dies? The source files are most likely CSV and will be human-readable in any number of years in the future
  * I don't actually want to edit the imported data! I just want to assign categories to certain matching statements.
  * I will never have to edit imported data, as all my category-assignment will be done for *all* statements.
  * Is this going to be slow? Are you kidding me, unless you got billions of statements, you won't even notice it!

## Code layout

| Crate | Role |
|---|---|
| `crates/receipt` | reads receipt photos: OCR and shop formats |
| `crates/core` | all program logic; prints nothing and knows nothing of HTTP |
| `crates/server` | web pages, app API, login: translates HTTP to core calls |
| `crates/spenben` | the `spenben` command: translates arguments to core calls and prints results |

A crate only uses the ones above it in this table. Logic in a server handler or a command
belongs in `core`.

## Receipts (Kundenbeleg / Einkaufszettel)

The `receipt` crate reads phone photos of shop receipts with the PaddleOCR PP-OCRv6 models,
run in pure Rust by [tract](https://github.com/sonos/tract). Photos may be tilted, sideways or upside down.
Shop layouts are described in `formats/receipts/*.toml`.
Other shops are read by the words most German receipts share, such as "Summe" or "Rückgeld", with
more mistakes in the items. This keeps small local shops, which would show where you live, out of the repo.

Download the models once (about 30 MB):

```sh
mkdir -p models && cd models
curl -L -o pp-ocrv6_small_det.onnx https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/28fe5895c24fd108c19eb3e8479f4ab385fbfc62/inference.onnx
curl -L -o pp-ocrv6_small_rec.onnx https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/b8f84f0b80c529de40b4fbb3544b84fa7233a513/inference.onnx
curl -LO https://raw.githubusercontent.com/PaddlePaddle/PaddleOCR/v3.8.0/ppocr/utils/dict/ppocrv6_dict.txt
```

Then read a receipt (use `--release`; the models are very slow in a debug build):

```sh
cargo run --release -p receipt -- models formats/receipts photo.jpg
```

If the items don't add up to the printed total, the OCR text is printed. Save it as `.txt`,
fix it, and pass the `.txt` file instead of the photo.

### Data folder and database

`spenben` keeps the sources in `data/` and derives an SQLite database from them:

```text
data/receipts/<sha256>.jpg               photo
data/receipts/<sha256>.txt               hand-corrected text, wins over OCR
data/statements/<account>/account.toml   format = "dkb_new"
data/statements/<account>/*.csv          bank exports, overlaps are counted once
data/paperless.json                      copy of the invoices in Paperless
```

```sh
spenben add-receipt photo.jpg   # store and read one photo
spenben rebuild                 # recreate data/spenben.sqlite from data/
```

### Server for the app and the browser

```sh
export SPENBEN_TOKEN=$(openssl rand -hex 32)   # keep it: the app needs the same token
spenben serve --listen 0.0.0.0:8080
```

To set up the app, log in with the browser and open **Phone**: it shows a QR code with the
server's address, the token and the certificate pin. Scan it in the app with **Scan QR**.
Without a browser, `spenben pair --url https://192.168.1.10:8080` shows the same code in the
terminal.

- `POST /receipts`, body: the photo, `Content-Type: image/jpeg` or `image/png`.
  Answers `202 {"id": ..., "status": "pending"}`, or `200` with the result if the photo is known.
- `GET /receipts/<id>`: `status` is `pending`, `ok`, `unbalanced` (items don't add up to
  the total) or `unparsed` (see `error`).

Both need `Authorization: Bearer <token>`. The server speaks HTTPS with a certificate it
creates on first start (`data/server.crt` and `server.key`). No certificate authority signs
it, as a home server rarely has a domain name; instead the app accepts only the certificate
whose SHA-256 it got by pairing. Deleting the two files makes a new certificate, and the app
must be paired again.

Behind your own web server with a normal certificate, tick that option on the **Phone** page
(or use `spenben pair --public-certificate`), which leaves the pin out. If that web server is on
the same machine or behind a tunnel, `spenben serve --http` turns off the server's own HTTPS. The app
refuses plain `http://` to addresses outside private networks (10.x, 172.16–31.x, 192.168.x,
fc00::/7).

### Hosting at home, reachable through a VPS

`deploy/` has Docker files for a server at home that is reachable from the internet without an
open port on the router or a fixed address. The home server connects out to the VPS over SSH; on
the VPS, Caddy holds the public certificate:

```text
phone, browser -> Caddy (VPS) -> SSH <- connection from home <- spender-bender (home)
```

Caddy decrypts the traffic, so whoever controls the VPS could read it. Nobody else in between can.

1. **At home**: in `deploy/home`, copy `env.example` to `.env`, fill it in, and run
   `docker compose up -d --build`. `docker compose logs tunnel` then shows the tunnel's public key.
2. **On the VPS**: copy `deploy/vps/tunnel.conf` there and run as root, with that key:

   ```sh
   useradd --system --shell /usr/sbin/nologin tunnel
   echo 'ssh-ed25519 AAAA... spender-bender-tunnel' > /etc/ssh/tunnel_keys
   install -m644 tunnel.conf /etc/ssh/sshd_config.d/
   sshd -t && systemctl reload ssh    # the service is called sshd on some systems
   ```

   The tunnel connects within seconds. If your SSH settings have `AllowUsers`, add `tunnel`.
3. **Caddy**: add `deploy/vps/Caddyfile.example` to the Caddyfile with your domain, and reload Caddy.
   For HTTPS inside the tunnel too, set `SPENBEN_HTTP=false` in `.env` and use its second block.
4. **Phone**: open the **Phone** page through the new address and scan the code.

Other services at home can use the same tunnel: add them to `TUNNELS` in `.env`, have their
compose file join the external network `tunnel`, and add a Caddy block with
`reverse_proxy 127.0.0.1:<port>`.

The token is the only protection of the login, so make it random as shown in `env.example`.
`data/` is the only copy of your photos and bank exports: back it up to another device.

### Invoices from Paperless

The server can read invoices from [Paperless-ngx](https://docs.paperless-ngx.com). It never changes
anything there. Set these variables, or put them into `.env` in `deploy/home`:

| Variable | |
| --- | --- |
| `PAPERLESS_URL` | e.g. `https://paperless.example.com`; without it, nothing is read |
| `PAPERLESS_INTERNAL_URL` | where to fetch from, if not from `PAPERLESS_URL`, e.g. `http://192.168.1.10:8000`; links still use `PAPERLESS_URL` |
| `PAPERLESS_TOKEN` | the API token of a Paperless user |
| `PAPERLESS_TAG` | reads only documents with this tag, instead of all that the user may see |
| `PAPERLESS_FROM` | leaves out documents before this day, e.g. `2026-01-01` |

Use a separate Paperless user who may only view documents, and share only the invoices with it. A
workflow in Paperless can do that for each document of a type. Documents without an owner are visible
to every user.

The server reads the documents when it starts and then every hour. Their number, title, date and text
are kept in `data/paperless.json`, not the files themselves.

**Invoices** then shows which payment belongs to each invoice. A bank line with the same amount, up to
14 days before or after the invoice, whose payee the invoice names, is linked right away if it is the
only one and fits no other invoice. Otherwise the page asks. If there is no such line, it suggests a
later payment to that payee with up to 15 € on top, as after a reminder, any payment of the
same amount, and larger payments to that payee, as one payment can cover several invoices. Money that came in from
the payee with the same amount counts as the refund for a credit note. The answers are in `data/invoices.toml`; saying **Wrong** to an automatic link is one, too.
A bank line in **Transactions** links to its invoice, or shows "invoice?" for a suggested one. It never changes an amount: only bank lines count.

### Web interface

Open the server's address in a browser, e.g. `https://192.168.1.10:8080`, and log in with the
token. The browser warns once about the certificate, as no authority signed it: compare the
fingerprint it shows (SHA-256) with the pin `spenben serve` prints, then accept it.

- **Spending**: spending per month and group as a chart and a table, filtered by dates and
  accounts, with buttons for common periods, also as an Excel download. Transfers between two of the selected accounts are
  left out, if the bank format has an `iban` column. Groups come from the **Groups** page.
- **Groups**: sort payees into groups by clicking, largest amounts first. Payments that
  clearly fit what you sorted get their group by themselves; less clear ones
  get a suggestion to confirm, both with the words they come from. Click on the number of
  payments to sort them one by one, as with PayPal, which is one payee for many shops. A group
  can also be money you saved, which isn't part of the spending total, or be left out. Kept in
  `data/sorting.toml`. The order is: your click on a payment, your click on a payee,
  automatic.
- **Receipts**: all receipts with their status and bank line; upload photos here too. A
  receipt's page shows the photo, the items found and the text they were read from. Fixing
  a misread price or name in that text and saving reads the receipt again; the corrected
  text is kept as `receipts/<id>.txt` and wins over OCR from then on.
- **Accounts**: create an account for each bank account with its bank format, then upload
  its CSV exports. Exports may overlap; repeated lines count once. A file the format can't
  read is refused.

- **Settings**: `links.toml` as text, checked before saving; a broken regular expression or a
  misspelled key is refused.

`formats/words/` helps with sorting: common shops and words by section, short forms such as
"Apo", and words that say nothing about a group. Once two payees of a section are in one of
your groups, or a group has the section's name, the rest of the section follows. Add shops or
another language there.

New receipts and exports are linked to each other right away. A login lasts 30 days, or
until the server restarts.

### Android app

`android/` holds the phone app. Opening it starts the camera; after the photo it shows the
list of receipts and what the server found. Photos wait on the phone until the server answers,
also after the app is closed.

```sh
cd android && ./gradlew installDebug
```

On first start, scan the QR code from the **Phone** page, or enter the URL, token and pin by hand.

### Linking receipts to bank lines

`rebuild` links each card receipt to the bank line with the same amount, booked 0–3 days
later, that names the shop. If the bank names a shop differently, add a `bank` regex to its
format in `formats/receipts/`.

Only bank lines count as spending. A linked receipt shows what was bought, below its bank line;
a receipt without a bank line, such as a cash receipt, only appears under **Receipts**. A cash
withdrawal counts as spending on the day it is booked.

`rebuild` lists card receipts it could not link. Fix them in `data/links.toml`; a receipt is
named by the start of its photo file name:

```toml
# Receipts without a bank line, e.g. paid with a card whose statements aren't imported.
no_link = ["b6bc3f6bb8bd"]

[[link]]
receipt = "0d7995d5dc1a"
account = "giro"
date = 2026-11-24
cents = -2973
```

### Spending report

```sh
spenben spending -g my_groups.toml --from 2026-01-01 -o spending.xlsx
```

Like `report`, but over all imported accounts. Without `-g`, groups come from the **Groups** page.
With a group file, only its lines count, and the first matching line wins.
