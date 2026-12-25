import json
from pathlib import Path

from .models import Report


def main() -> None:
    out = Path(__file__).resolve().parents[2] / "schema" / "report.schema.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(Report.model_json_schema(), indent=2) + "\n")
    print(f"wrote {out}")
