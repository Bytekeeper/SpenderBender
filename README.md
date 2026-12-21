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

Download the models once (about 30 MB):

```sh
mkdir -p models && cd models
for f in pp-ocrv6_small_det.onnx pp-ocrv6_small_rec.onnx ppocrv6_dict.txt; do
  curl -LO https://github.com/GreatV/oar-ocr/releases/download/v0.7.0/$f
done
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
(or use `spenben pair --public-certificate`), which leaves the pin out. The app
refuses plain `http://` to addresses outside private networks (10.x, 172.16–31.x, 192.168.x,
fc00::/7).

### Hosting at home, reachable through a VPS

`deploy/` has Docker files for a server at home that is reachable from the internet without an
open port on the router or a fixed address. The home server connects out to the VPS with
[frp](https://github.com/fatedier/frp); on the VPS, Caddy holds the public certificate:

```text
phone, browser -> Caddy (VPS) -> frp <- connection from home <- spender-bender (home)
```

Caddy decrypts the traffic, so whoever controls the VPS could read it. Nobody else in between can.

1. **At home**: in `deploy/home`, copy `env.example` to `.env`, fill it in, and run
   `docker compose up -d --build`. This creates `data/server.crt` on first start.
2. **On the VPS**, with the files from `deploy/vps`, as root (`arm64` instead of `amd64` on ARM):

   ```sh
   V=0.72.1; F=frp_${V}_linux_amd64
   curl -LO https://github.com/fatedier/frp/releases/download/v$V/$F.tar.gz
   curl -L https://github.com/fatedier/frp/releases/download/v$V/frp_sha256_checksums.txt |
     sha256sum -c --ignore-missing
   tar xzf $F.tar.gz && install $F/frps /usr/local/bin/
   install -Dm644 frps.toml /etc/frp/frps.toml
   install -m600 /dev/null /etc/frp/env    # then put FRP_TOKEN=... in it, the same as at home
   install -m644 frps.service /etc/systemd/system/
   systemctl enable --now frps
   ```

   Open TCP port 7000 in the firewall. Use the same frp version as in `deploy/home/compose.yaml`.
   The same frp server can serve other services at home too. Each needs its own frp client entry
   with a unique `name` and a free `remotePort` from 18081 to 18099, and its own Caddy block with
   `reverse_proxy 127.0.0.1:<remotePort>`.
3. **Caddy**: copy `data/server.crt` (not `server.key`) to `/etc/caddy/spender-bender.crt` on the
   VPS, add `Caddyfile.example` to the Caddyfile with your domain, and reload Caddy.
4. **Phone**: open the **Phone** page through the new address and scan the code.

The token is the only protection of the login, so make it random as shown in `env.example`.
`data/` is the only copy of your photos and bank exports: back it up to another device.

### Web interface

Open the server's address in a browser, e.g. `https://192.168.1.10:8080`, and log in with the
token. The browser warns once about the certificate, as no authority signed it: compare the
fingerprint it shows (SHA-256) with the pin `spenben serve` prints, then accept it.

- **Spending**: spending per month and group as a chart and a table, filtered by dates and
  accounts, also as an Excel download. Transfers between two of the selected accounts are
  left out, if the bank format has an `iban` column. Groups come from `data/groups.toml` (see "Spending
  report"), read on every page load.
- **Groups**: sort payees into groups by clicking, largest amounts first. Payments that
  clearly fit what you or your rules sorted get their group by themselves; less clear ones
  get a suggestion to confirm, both with the words they come from. Click on the number of
  payments to sort them one by one, as with PayPal, which is one payee for many shops. A group
  can also be money you saved, which isn't part of the spending total, or be left out. Kept in
  `data/sorting.toml`. The order is: your click on a payment, your click on a payee,
  `groups.toml`, automatic.
- **Receipts**: all receipts with their status and bank line; upload photos here too. A
  receipt's page shows the photo, the items found and the text they were read from. Fixing
  a misread price or name in that text and saving reads the receipt again; the corrected
  text is kept as `receipts/<id>.txt` and wins over OCR from then on.
- **Accounts**: create an account for each bank account with its bank format, then upload
  its CSV exports. Exports may overlap; repeated lines count once. A file the format can't
  read is refused.

- **Settings**: `groups.toml` and `links.toml` as text, checked before saving; a broken
  regular expression or a misspelled key is refused. Parties and receipt items without a
  group are listed next to the groups.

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

Cash receipts are paid from cash withdrawals: each from the oldest withdrawal, at most 60 days
old, that still has cash left. `data/links.toml` says which bank lines are withdrawals.

The view `spending` has every bank line once, but with receipts in place of the lines they
explain: a card payment becomes the receipt's items, and a cash withdrawal becomes the items
of the cash receipts it paid plus a "Cash without receipt" row for the rest.

`rebuild` lists card receipts it could not link. Fix them in `data/links.toml`; a receipt is
named by the start of its photo file name:

```toml
# Bank lines that are cash withdrawals, searched in the parties and description.
cash_withdrawal = '(?i)\b(KSK|VB|Kreissparkasse|Volksbank|Sparkasse|Landesbank)\b.*Debitkartenumsatz'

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

Like `report`, but over all imported accounts and with receipt items in place of the bank
lines they explain. Items without a match in the `[items]` section of the group file count in
their shop's group, so food from a supermarket stays "Lebensmittel" without any lines; only
the other things bought there need one. In both sections, the first matching line wins.

```toml
[items]
"pfand" = "Pfand"
"toilettenpapier|topa|zahnpasta" = "Drogerie"
```

`spenben spending` lists the items without a group, to help write these lines. With
`-a <account>`, add `-a cash` to keep the cash receipts.
