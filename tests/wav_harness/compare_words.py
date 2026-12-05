"""Compare the word streams recorded from the Python and the Rust runs.

Event-by-event comparison of (index, text, is_final). A difference is a
port bug (or GPU/CPU non-determinism in the ASR model, noted as such).
"""

import json
import sys


def load(path):
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


def main(py_path, rs_path) -> None:
    py = load(py_path)
    rs = load(rs_path)
    print(f"python: {len(py)} word events, rust: {len(rs)} word events")

    mismatch = 0
    for i in range(max(len(py), len(rs))):
        a = py[i] if i < len(py) else None
        b = rs[i] if i < len(rs) else None
        if a is None or b is None:
            missing = "rust" if b is None else "python"
            present = a or b
            print(f"[{i}] MISSING in {missing}: {present}")
            mismatch += 1
        elif (a["index"], a["text"], a["is_final"]) != (
            b["index"],
            b["text"],
            b["is_final"],
        ):
            print(f"[{i}] MISMATCH: python={a} rust={b}")
            mismatch += 1

    if mismatch == 0:
        finals = [w["text"] for w in rs if w["is_final"]]
        print(f"IDENTICAL word streams ({len(rs)} events)")
        print(f"transcript: {' '.join(finals)}")
    else:
        print(f"{mismatch} difference(s)")
        sys.exit(1)


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])