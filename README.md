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
