import numpy as np
import pandas as pd

from .models import Report


def summarize(name: str, values: list[float]) -> Report:
    s = pd.Series(np.asarray(values, dtype=float))
    return Report(name=name, mean=float(s.mean()), stddev=float(s.std(ddof=0)), samples=int(s.size))
