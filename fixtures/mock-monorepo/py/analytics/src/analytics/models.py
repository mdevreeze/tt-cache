from pydantic import BaseModel


class Report(BaseModel):
    """Analytics report; its JSON schema is consumed by apps/web at bundle time."""

    name: str
    mean: float
    stddev: float
    samples: int
