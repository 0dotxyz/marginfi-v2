#!/usr/bin/env python3
"""Set the published Project 0 IDL name without renaming the Rust program."""

import argparse
import json
from pathlib import Path


def prepare_idl(path: Path) -> None:
    idl = json.loads(path.read_text())
    metadata = idl.get("metadata")
    if not isinstance(metadata, dict) or metadata.get("name") not in (
        "marginfi",
        "project0",
    ):
        raise ValueError("Expected a marginfi or project0 IDL; refusing to rename another program")
    metadata["name"] = "project0"
    path.write_text(json.dumps(idl, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("idl", type=Path, help="Generated marginfi IDL JSON to update in place")
    args = parser.parse_args()
    prepare_idl(args.idl)
