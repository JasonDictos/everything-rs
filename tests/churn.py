#!/usr/bin/env python3
"""Seeded random filesystem churn for the live tests.

    churn.py ROOT SEED OPS

Applies OPS random operations under ROOT: creates, directories, renames within and
across directories, moved subtrees, deletes, recursive deletes, hardlinks, symlinks,
replace-by-rename, bursts in one directory, and deep chains. Names include spaces,
Unicode, newlines, glob characters, leading dashes, dot files and 255-byte names.
The same ROOT state, SEED and OPS always give the same result.
"""
import os
import random
import shutil
import sys

root, seed, nops = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
rnd = random.Random(seed)
uniq = [0]

WORDS = ["alpha", "beta", "report", "main", "index", "data", "notes", "IMG", "build", "cache", "x", "Makefile", "README"]
EXTS = ["", ".txt", ".rs", ".c", ".h", ".PDF", ".tar.gz", ".o", ".log"]
AWKWARD = [
    "with space", " leading", "trailing ", "tab\there", "new\nline", "-dash", "--double", "star*name", "quest?ion",
    "brack[et]", "back\\slash", "quote'\"s", "ünïcödé", "日本語", "emoji-🙂", ".hidden", "..twodots", "semi;colon", "dollar$var",
    "x" * 255, "é" * 127,
]


def name():
    uniq[0] += 1
    r = rnd.random()
    if r < 0.12:
        base = rnd.choice(AWKWARD)
        # Keep within 255 bytes when a suffix is added.
        return base if len(base.encode()) > 240 else f"{base}{rnd.randrange(50)}"
    if r < 0.2:
        # Deliberately collide with names used elsewhere in the tree.
        return rnd.choice(WORDS) + rnd.choice(EXTS)
    return f"{rnd.choice(WORDS)}_{seed}_{uniq[0]}{rnd.choice(EXTS)}"


def scan():
    dirs, files = [root], []
    for d, ds, fs in os.walk(root):
        if os.path.basename(d) == "lost+found":
            ds[:] = []
            continue
        ds[:] = [x for x in ds if x != "lost+found"]
        dirs += [os.path.join(d, x) for x in ds]
        files += [os.path.join(d, x) for x in fs]
    return dirs, files


def attempt(fn):
    try:
        fn()
    except OSError:
        pass


def touch(p):
    with open(p, "ab"):
        pass


dirs, files = scan()
for i in range(nops):
    if i % 40 == 0:
        dirs, files = scan()
    d = rnd.choice(dirs)
    f = rnd.choice(files) if files else None
    crowded = len(dirs) > 500
    op = rnd.choices(
        ["create", "mkdir", "rename", "move", "movedir", "delete", "rmtree", "link", "symlink", "replace", "burst", "purge", "chain"],
        [30, 4 if crowded else 12, 8, 8, 6, 14, 12 if crowded else 4, 4, 4, 4, 2, 2, 0 if crowded else 2],
    )[0]
    if op == "create":
        attempt(lambda: touch(os.path.join(d, name())))
    elif op == "mkdir":
        attempt(lambda: os.mkdir(os.path.join(d, name())))
    elif op == "rename" and f:
        attempt(lambda: os.rename(f, os.path.join(os.path.dirname(f), name())))
    elif op == "move" and f:
        attempt(lambda: os.rename(f, os.path.join(d, name())))
    elif op == "movedir":
        src = rnd.choice(dirs)
        if src != root and not (d + os.sep).startswith(src + os.sep):
            attempt(lambda: os.rename(src, os.path.join(d, name())))
            dirs, files = scan()
    elif op == "delete" and f:
        attempt(lambda: os.unlink(f))
    elif op == "rmtree":
        victim = rnd.choice(dirs)
        if victim != root:
            shutil.rmtree(victim, ignore_errors=True)
            dirs, files = scan()
    elif op == "link" and f:
        attempt(lambda: os.link(f, os.path.join(d, name())))
    elif op == "symlink":
        attempt(lambda: os.symlink(rnd.choice(["nowhere", "../x", f or "y"]), os.path.join(d, name())))
    elif op == "replace" and f:
        tmp = os.path.join(os.path.dirname(f), ".tmp-" + name()[:40])
        attempt(lambda: (touch(tmp), os.rename(tmp, f)))
    elif op == "burst":
        for k in range(rnd.randrange(50, 400)):
            attempt(lambda: touch(os.path.join(d, f"burst_{seed}_{i}_{k}")))
    elif op == "purge":
        for x in list(os.scandir(d)) if os.path.isdir(d) else []:
            if x.is_file(follow_symlinks=False) and rnd.random() < 0.7:
                attempt(lambda: os.unlink(x.path))
    elif op == "chain":
        p = d
        for _ in range(rnd.randrange(3, 25)):
            p = os.path.join(p, rnd.choice("abcdefgh") + str(rnd.randrange(9)))
        attempt(lambda: os.makedirs(p, exist_ok=True))
