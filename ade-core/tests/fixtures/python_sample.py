"""def fake_in_docstring(): pass"""
# def fake_in_comment(): pass
from pkg import util


class LedgerStore:
    def __init__(self) -> None:
        self.rows = []

    def append(self, row) -> None:
        self.rows.append(util.normalize(row))


def summarize(rows) -> int:
    label = "def fake_in_string(): pass"
    raw = r"def fake_in_raw_string(): pass"
    _ = (label, raw)
    return len(rows)
