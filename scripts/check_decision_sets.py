#!/usr/bin/env python3
"""Check that the decision sets share no story and no wording.

    python3 scripts/check_decision_sets.py SET.json SET.json [SET.json ...]

Prints counts, never a text: the secret set stays secret. Exits with 1 when
two sets share an invented name, a note or a question, or when more than 2 %
of the questions of one set have the same shape as one of another.
"""
import itertools
import json
import re
import sys
import unicodedata

WORD = re.compile(r"[^\W_]+", re.UNICODE)


def plain(text):
    text = unicodedata.normalize("NFKD", text.lower())
    return "".join(c for c in text if not unicodedata.combining(c))


def names(stories):
    """Words always capitalised, at least once inside a sentence."""
    inside, lower = set(), set()
    for text in texts(stories):
        for match in WORD.finditer(text):
            word = match.group()
            if word[0].islower():
                lower.add(plain(word))
            elif len(word) > 3 and word[0].isupper() and re.search(r"[\w,] $", text[: match.start()]):
                inside.add(plain(word))
    return inside - lower


def texts(stories):
    for story in stories:
        yield from (note["text"] for note in story["notes"])
        yield from (question["query"] for question in story["questions"])


def shape(query, known):
    """The question without its names and numbers."""
    words = [w for w in WORD.findall(query) if not any(c.isdigit() for c in w) and plain(w) not in known]
    return {tuple(plain(w) for w in words[i : i + 4]) for i in range(len(words) - 3)}


def alike(left, right):
    return bool(left and right) and len(left & right) / min(len(left), len(right)) >= 0.5


# Calendar and language names are shared by any two texts.
COMMON = set(
    "january february march april june july august september october november december "
    "monday tuesday wednesday thursday friday saturday sunday english french".split()
)


def main(paths):
    sets = []
    for path in paths:
        with open(path, encoding="utf-8") as source:
            data = json.load(source)
        stories = data["stories"]
        known = names(stories) - COMMON
        questions = [q["query"] for s in stories for q in s["questions"]]
        sets.append((data["set"], known, {plain(t) for t in texts(stories)}, [shape(q, known) for q in questions]))
    failed = False
    for (a, a_names, a_texts, a_shapes), (b, b_names, b_texts, b_shapes) in itertools.combinations(sets, 2):
        same_shape = sum(any(alike(x, y) for y in b_shapes) for x in a_shapes)
        shared = len(a_names & b_names)
        copies = len(a_texts & b_texts)
        bad = shared > 0 or copies > 0 or same_shape > 0.02 * len(a_shapes)
        failed |= bad
        print(f"{a} / {b}: shared names {shared}, identical texts {copies}, "
              f"questions of the same shape {same_shape}/{len(a_shapes)}{'  FAILED' if bad else ''}")
    return 1 if failed else 0


if __name__ == "__main__":
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1:]))
