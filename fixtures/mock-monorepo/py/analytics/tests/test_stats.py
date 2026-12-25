from analytics.stats import summarize


def test_summarize():
    r = summarize("x", [1.0, 2.0, 3.0])
    assert r.mean == 2.0
    assert r.samples == 3
