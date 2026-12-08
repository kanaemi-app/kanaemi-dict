"""Sample non-Wikipedia documents for the context-residual experiment."""
import argparse
import hashlib
import json
from collections import Counter
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("build", type=Path)
parser.add_argument("output", type=Path)
args = parser.parse_args()
selected = {}
counts = Counter()
for line in (args.build / "docs.jsonl").open():
    document = json.loads(line)
    source = document["source_id"]
    if source == "wikipedia-ja":
        continue
    remainder = int.from_bytes(
        hashlib.sha256(document["doc_id"].encode()).digest()[:8], "big"
    ) % 100
    split = "train" if remainder >= 10 else "dev" if remainder == 0 else "eval"
    limit = 20 if split == "train" else 3
    if counts[split, source] >= limit:
        continue
    counts[split, source] += 1
    document.update(units=[], split=split)
    selected[document["doc_id"]] = document
decoder = json.JSONDecoder()
for line in (args.build / "units.jsonl").open():
    # These are canonical JSONL records with doc_id as the first field.
    doc_id, _ = decoder.raw_decode(line, len('{"doc_id":'))
    document = selected.get(doc_id)
    if document is None or len(document["units"]) >= 500:
        continue
    unit = json.loads(line)
    assert unit["doc_id"] == document["doc_id"]
    if not any(unit.get(key) for key in ("compound", "numeric", "unknown_conjugation")):
        document["units"].append(unit)
args.output.mkdir(parents=True, exist_ok=True)
for split, filename in (
    ("train", "natural-train.json"),
    ("dev", "natural-dev.json"),
    ("eval", "natural-documents.json"),
):
    documents = [d for d in selected.values() if d["split"] == split]
    (args.output / filename).write_text(json.dumps(documents, ensure_ascii=False))
    print(split, len(documents), sum(len(d["units"]) for d in documents))
