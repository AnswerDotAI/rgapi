import _thread, json, os, sys, threading
from pathlib import Path

import pytest

from rgapi import MAXLEN
from rgapi import BlockResults, PathResults, Regex, SearchResults, compile, fd, fd_iter, rg, rg_iter, rgstr, search_path, search_text


def make_tree(tmp_path):
    (tmp_path / ".gitignore").write_text("ignored.txt\n*.log\n")
    (tmp_path / "src").mkdir()
    (tmp_path / "src" / "app.py").write_text("alpha\nTODO here\nomega\n")
    (tmp_path / "src" / "skip.log").write_text("TODO log\n")
    (tmp_path / "ignored.txt").write_text("TODO ignored\n")
    (tmp_path / ".hidden").write_text("TODO hidden\n")
    (tmp_path / "bin.dat").write_bytes(b"TODO\0\n")
    (tmp_path / "bad.txt").write_bytes(b"TODO\xff\n")

class Pretty:
    def __init__(self): self.texts = []
    def text(self, text): self.texts.append(text)


def test_fd_paths_preserve_names_and_root_links(tmp_path):
    target = tmp_path / "target"
    target.mkdir()
    file = target / "app.py"
    file.write_text("hello")
    link = tmp_path / "alias"
    link.symlink_to(target, target_is_directory=True)
    broken = tmp_path / "broken"
    broken.symlink_to("missing")
    file_link = tmp_path / "file-link"
    file_link.symlink_to(file)
    assert fd(root=target) == [file]
    assert fd(root=link) == [link] and fd(root=link)[0].is_symlink()
    assert fd(root=broken) == [broken] and fd(root=broken)[0].readlink() == Path("missing")
    assert fd(root=file_link) == [file_link]
    assert fd(root=link, follow_links=True) == [link / "app.py"]
    assert fd(root=file_link, follow_links=True) == [file_link]
    assert fd(root=broken, follow_links=True) == [broken]
    assert broken in fd(root=tmp_path, follow_links=True)
    assert fd(root=tmp_path, links=False) == [file]
    assert list(fd_iter(root=tmp_path, links=False)) == [file]
    assert broken not in fd(root=tmp_path, follow_links=True, links=False)
    assert fd(root=link, min_depth=1) == []
    assert "alias" in str(fd(root=link))
    if os.name != "posix": return
    names = [r"back\slash.py"]
    if sys.platform == "linux": names.append(os.fsdecode(b"raw-\xff.py"))
    for name in names:
        path = target / name
        path.write_text("native name")
        assert fd("^(back|raw)", target, include="*.py").count(path) == 1
        assert fd(root=path) == [path]
        assert next(fd_iter(root=path)).read_text() == "native name"


def test_fd_paths_respect_ignore_hidden_and_globs(tmp_path):
    make_tree(tmp_path)
    found = set(fd(root=str(tmp_path)))
    assert tmp_path/"src/app.py" in found
    assert tmp_path/"src/skip.log" not in found
    assert tmp_path/"ignored.txt" not in found
    assert tmp_path/".hidden" not in found
    assert all(isinstance(path, Path) and path.is_absolute() for path in found)
    assert tmp_path/".hidden" in set(fd(root=str(tmp_path), hidden=True))
    assert set(fd(root=str(tmp_path), glob="*.py")) == {tmp_path/"src/app.py"}
    assert set(fd(root=str(tmp_path), include="*.py")) == {tmp_path/"src/app.py"}
    assert set(fd(root=str(tmp_path), ext="py")) == {tmp_path/"src/app.py"}
    assert set(fd(root=str(tmp_path), exclude="*.py")) == {tmp_path/"bad.txt", tmp_path/"bin.dat"}
    assert set(fd(root=str(tmp_path))) == found

def test_ext_composes_as_and_with_include(tmp_path):
    from rgapi import nbrg
    make_tree(tmp_path)
    (tmp_path / "src" / "app.rs").write_text("alpha\nTODO here\n")
    write_nb(tmp_path / "one.ipynb", [_cell("code", ["foo = 1\n"], cid="c1")])
    write_nb(tmp_path / "two.ipynb", [_cell("code", ["foo = 2\n"], cid="c2")])
    assert set(fd(root=tmp_path, ext="py", include="src/*")) == {tmp_path/"src/app.py"}
    assert fd(root=tmp_path, ext="py", include="*.rs") == []
    assert set(fd(root=tmp_path, ext=[".py", "*.rs"], include="app*")) == {tmp_path/"src/app.py", tmp_path/"src/app.rs"}
    assert [r.path for r in rg("TODO", tmp_path, ext="rs", include="app*")] == ["src/app.rs"]
    assert rg("TODO", tmp_path, ext="py", glob="*.rs", paths=True) == []
    assert [c.cell_id for c in nbrg("foo", tmp_path, include="one.ipynb")] == ["c1"]
    assert [c.cell_id for c in nbrg("foo", tmp_path, glob="two*")] == ["c2"]

def test_fd_pattern_is_basename_regex_with_smart_case(tmp_path):
    (tmp_path / "nested").mkdir()
    for name in ("App.py", "app.rs", "other.py"): (tmp_path / "nested" / name).touch()
    (tmp_path / "match-dir").mkdir()
    (tmp_path / "match-dir" / "other.txt").touch()

    assert set(fd(r"^app\.(py|rs)$", tmp_path)) == {tmp_path/"nested/App.py", tmp_path/"nested/app.rs"}
    assert fd(r"^App\.py$", tmp_path) == [tmp_path/"nested/App.py"]
    assert fd(r"match-dir", tmp_path) == []
    with pytest.raises(ValueError): fd(r"(", tmp_path)

def test_pathlike_arguments_and_expanduser(tmp_path, monkeypatch):
    from rgapi import search_nb
    make_tree(tmp_path)
    write_nb(tmp_path / "one.ipynb", [_cell("code", ["TODO\n"], cid="c1")])
    assert tmp_path/"src/app.py" in fd(root=tmp_path)
    assert fd(root=tmp_path, path_re=r"\.py$") == [tmp_path/"src/app.py"]
    assert [r.path for r in rg("TODO", tmp_path, include="*.py")] == ["src/app.py"]
    assert list(rg_iter("TODO", tmp_path, include="*.py")) == rg("TODO", tmp_path, include="*.py")
    matcher = compile("TODO")
    text_label = tmp_path / "memory.txt"
    assert search_text(matcher, "TODO\n", path=text_label)[0].path == str(text_label)
    display = tmp_path / "display.py"
    assert search_path(matcher, tmp_path / "src" / "app.py", display_path=display)[0].path == str(display)
    nb_display = tmp_path / "display.ipynb"
    assert search_nb("TODO", tmp_path / "one.ipynb", display_path=nb_display)[0].path == str(nb_display)

    monkeypatch.setenv("HOME", str(tmp_path))
    assert fd(root="~", glob="*.py") == [tmp_path/"src/app.py"]


def test_relative_root_spellings(tmp_path, monkeypatch):
    from rgapi import ls, nbrg, nbrg_iter, search_nb
    make_tree(tmp_path)
    write_nb(tmp_path / "one.ipynb", [_cell("code", ["read_csv(x)\n"], cid="c1")])
    monkeypatch.chdir(tmp_path)
    for root in (".", "./", "src/..", tmp_path):
        base = Path(root).absolute()
        assert fd(root=root, ext="py") == [base/"src/app.py"]
        assert fd(root=root, path_re=r"\.py$") == [base/"src/app.py"]
        assert base/"src" in ls(root)
        assert [r.path for r in rg("TODO", root, ext="py")] == ["src/app.py"]
        assert [r.path for r in rg_iter("TODO", root, ext="py")] == ["src/app.py"]
        assert [c.cell_id for c in nbrg("read_csv", root)] == ["c1"]
        assert [c.cell_id for c in nbrg_iter("read_csv", root)] == ["c1"]
    matcher = compile("TODO")
    for path in ("src/app.py", "./src/app.py", "src/../src/app.py"):
        assert search_path(matcher, path)[0].line == "TODO here"
        assert fd(root=path) == [Path(path).absolute()]
        assert [r.path for r in rg("TODO", path)] == ["app.py"]
    for path in ("one.ipynb", "./one.ipynb", "src/../one.ipynb"):
        assert [c.cell_id for c in search_nb("read_csv", path)] == ["c1"]
        assert [c.cell_id for c in nbrg("read_csv", path)] == ["c1"]


def test_path_filters_prune_dirs_and_follow_links(tmp_path):
    (tmp_path / "src").mkdir()
    (tmp_path / "src" / "app.py").write_text("TODO src\n")
    (tmp_path / "src" / "note.txt").write_text("TODO text\n")
    (tmp_path / "skip").mkdir()
    (tmp_path / "skip" / "app.py").write_text("TODO skip\n")
    (tmp_path / "b.py").write_text("TODO b\n")
    (tmp_path / "a.py").write_text("TODO a\n")

    assert set(fd(root=str(tmp_path), path_re=r"\.py$")) == {tmp_path/p for p in ("a.py", "b.py", "skip/app.py", "src/app.py")}
    assert fd(root=str(tmp_path), path_re=r"src/.*\.py$") == [tmp_path/"src/app.py"]
    assert set(fd(root=str(tmp_path), path_re=r"\.py$", skip_path_re=r"(^|/)b\.py$", skip_dir="skip")) == {tmp_path/"a.py", tmp_path/"src/app.py"}
    assert fd(root=str(tmp_path), path_re=r"\.txt$") == [tmp_path/"src/note.txt"]
    assert {r.path for r in rg("TODO", str(tmp_path), path_re=r"\.py$", skip_dir_re=r"^skip$")} == {"a.py", "b.py", "src/app.py"}

    link = tmp_path / "linked"
    try: link.symlink_to(tmp_path / "src", target_is_directory=True)
    except OSError: return
    assert fd(root=str(tmp_path), path_re=r"linked/.*\.py$", follow_links=False) == []
    assert fd(root=str(tmp_path), path_re=r"linked/.*\.py$", follow_links=True) == [tmp_path/"linked/app.py"]

def test_rgignore_is_honored(tmp_path):
    (tmp_path / ".rgignore").write_text("only_rg.txt\n")
    (tmp_path / "only_rg.txt").write_text("hi\n")
    (tmp_path / "keep.txt").write_text("hi\n")
    assert set(fd(root=str(tmp_path))) == {tmp_path/"keep.txt"}
    assert set(fd(root=str(tmp_path), ignore=False)) == {tmp_path/"keep.txt", tmp_path/"only_rg.txt"}

def test_rgignore_can_override_gitignore(tmp_path):
    (tmp_path / ".gitignore").write_text("*/\n")
    (tmp_path / ".rgignore").write_text("!*/\n")
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "app.py").write_text("hi\n")
    assert tmp_path/"sub/app.py" in set(fd(root=str(tmp_path)))

def test_depth_size_and_filesystem_options(tmp_path):
    (tmp_path / "top.txt").write_text("TODO\n")
    sub = tmp_path / "sub"
    sub.mkdir()
    (sub / "small.txt").write_text("TODO\n")
    (sub / "large.txt").write_text("TODO large\n")

    assert fd(root=str(tmp_path), max_depth=1) == [tmp_path/"top.txt"]
    assert set(fd(root=str(tmp_path), min_depth=2)) == {sub/"large.txt", sub/"small.txt"}
    assert set(fd(root=str(tmp_path), max_filesize=5)) == {sub/"small.txt", tmp_path/"top.txt"}
    assert set(fd(root=str(tmp_path), same_file_system=True)) == {sub/"large.txt", sub/"small.txt", tmp_path/"top.txt"}
    assert [r.path for r in rg("TODO", str(tmp_path), min_depth=2, max_filesize=5)] == ["sub/small.txt"]


def test_lnhash_matches_fastcore(tmp_path):
    from fastcore.tools import lnhash as py_hash
    make_tree(tmp_path)
    for row in rg(".", str(tmp_path)): assert row.lnhash == py_hash(row.line_number, row.line)


def test_rg_returns_structured_matches_context_and_relative_paths(tmp_path):
    make_tree(tmp_path)
    res = rg("TODO", str(tmp_path), context=1)
    assert isinstance(res, SearchResults)
    assert [(r.kind, r.path, r.line_number, r.line, r.matches) for r in res] == [
        ("before", "src/app.py", 1, "alpha", []),
        ("match", "src/app.py", 2, "TODO here", [(0, 4)]),
        ("after", "src/app.py", 3, "omega", [])]
    assert rg("TODO", str(tmp_path), include="*.py") == [res[1]]
    assert rg("TODO", str(tmp_path), ext="py") == [res[1]]
    assert rg("TODO", str(tmp_path), exclude="*.py") == []
    assert rg("TODO", str(tmp_path), max_depth=1) == []
    stream = rg_iter("TODO", str(tmp_path), context=1)
    assert iter(stream) is stream
    assert list(stream) == res
    assert list(rg_iter("TODO", str(tmp_path), include="*.py")) == [res[1]]
    assert rg("TODO", str(tmp_path), paths=True) == [tmp_path/"src/app.py"]
    assert rg("TODO", str(tmp_path), count=True) == 1
    try: rg("TODO", str(tmp_path), paths=True, count=True)
    except AssertionError as e: assert "mutually exclusive" in str(e)
    else: assert False
    addr = res[1].lnhash.split("|")
    assert addr[0] == "2" and len(addr[1]) == 2 and addr[2:] == [""]
    assert all(c in 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_' for c in addr[1])
    expected = (f'SearchLine(kind="match", path="src/app.py", line_number=2, lnhash="{res[1].lnhash}", '
        'line="TODO here", matches=[(0, 4)])')
    assert repr(res[1]) == expected
    assert str(res[0]) == "src/app.py-1-alpha"
    assert str(res[1]) == "src/app.py:2:TODO here"
    assert str(res) == "src/app.py-1-alpha\nsrc/app.py:2:TODO here\nsrc/app.py-3-omega"
    hashed = rg("TODO", str(tmp_path), context=1, lnhashs=True)
    assert hashed == res
    assert str(hashed[0]) == f"src/app.py-{hashed[0].lnhash}alpha"
    assert str(hashed[1]) == f"src/app.py:{hashed[1].lnhash}TODO here"
    assert str(hashed) == "\n".join(str(row) for row in hashed)
    assert list(rg_iter("TODO", str(tmp_path), context=1, lnhashs=True)) == hashed
    p = Pretty()
    res._repr_pretty_(p, False)
    assert p.texts == [str(res)]
    p = Pretty()
    res[1]._repr_pretty_(p, False)
    assert p.texts == [str(res[1])]
    assert repr(stream) == "RgIter(row stream)"
    assert str(stream) == repr(stream)


def test_rg_str_truncates_long_lines(tmp_path):
    long = "x" * 200
    (tmp_path / "a.py").write_text(f"TODO {long}\n")
    short = "TODO é" + "y" * 200  # multibyte char before the cut point
    (tmp_path / "b.py").write_text(short + "\n")
    res = rg("TODO", str(tmp_path))
    line_a = next(r for r in res if r.path == "a.py")
    assert line_a.line == f"TODO {long}"                       # data stays full
    s = str(line_a)
    assert s == f"a.py:1:{('TODO ' + long)[:MAXLEN]}…"       # display truncated + ellipsis
    assert repr(line_a).endswith(f'line="TODO {long}", matches=[(0, 4)])')
    line_b = next(r for r in res if r.path == "b.py")
    assert str(line_b) == f"b.py:1:{short[:MAXLEN]}…"        # char-safe, no panic on é



def test_rg_summary_groups_blocks_with_block_context(tmp_path):
    src = "intro one\nintro two\n\nTODO first\nline\nTODO again\n   \nlast\n"
    (tmp_path/"a.py").write_text(src)
    res = rg("TODO", tmp_path, summary=True, context=1, maxlen=20)
    assert type(res) is BlockResults and res.complete
    assert [(b.kind,b.start_line,b.end_line) for b in res] == [
        ("context",1,2), ("match",4,6), ("context",8,8)]
    block = res[1]
    assert block.source == "TODO first\nline\nTODO again"
    assert [m.line_number for m in block.matches] == [4,6]
    assert str(block) == r"a.py:4-6:TODO first¶line¶TODO…"
    assert str(res).splitlines()[0] == r"a.py:1-2-intro one¶intro two"
    assert res[0].asdict()["source"] == "intro one\nintro two"
    with pytest.raises(AssertionError): rg("TODO", tmp_path, summary=True, count=True)
    with pytest.raises(AssertionError): rg("TODO", tmp_path, summary=True, paths=True)
    hashed = rg("TODO", tmp_path, summary=True, lnhashs=True, maxlen=20)
    hblock = hashed[0]
    assert str(hblock) == f"a.py:{hblock.start_lnhash},{hblock.end_lnhash}:TODO first¶line¶TODO…"
    assert hblock.asdict()["start_lnhash"] == hblock.start_lnhash

    (tmp_path/"a.py").write_text("before\n\nTODO one\n\nbetween\n\nTODO two\n\nafter\n")
    limited = rg("TODO", tmp_path, summary=True, before_context=1, after_context=3, max_results=1)
    assert limited.stop_reason == "max_results"
    assert [(b.kind,b.source) for b in limited] == [
        ("context","before"), ("match","TODO one"), ("context","between"), ("context","after")]

@pytest.mark.parametrize("pattern", ["TODO", r"(TO)D(?!X)O"])
def test_search_path_skips_binary_and_invalid_utf8(tmp_path, pattern):
    (tmp_path / "bin.dat").write_bytes(b"TODO before\n\0TODO after\n")
    matcher = compile(pattern)
    assert search_path(matcher, tmp_path / "bin.dat") == []
    for data in [b"TODO\xff\n", b"\xffTODO\n"]:
        (tmp_path / "bad.txt").write_bytes(data)
        assert search_path(matcher, tmp_path / "bad.txt") == []


def test_rg_keyboard_interrupt_cancels(tmp_path):
    (tmp_path / "big.txt").write_text("alpha beta gamma\n" * 1_000_000)
    timer = threading.Timer(0.001, _thread.interrupt_main)
    try:
        with pytest.raises(KeyboardInterrupt):
            timer.start()
            rg("needle_that_is_not_present", str(tmp_path))
    finally: timer.cancel()

def test_direct_regex_and_search_apis(tmp_path):
    make_tree(tmp_path)
    matcher = compile("todo")
    smart_matcher = compile("todo", smart_case=True)
    assert isinstance(matcher, Regex)
    assert not matcher.is_match("TODO")
    assert smart_matcher.is_match("TODO")
    assert matcher.finditer("todo TODO") == [(0, 4)]
    assert smart_matcher.finditer("todo TODO") == [(0, 4), (5, 9)]
    assert repr(matcher) == 'Regex("todo")'
    assert str(matcher) == repr(matcher)
    assert repr(compile("todo", case_sensitive=True)) == 'Regex("todo", case_sensitive=True)'
    assert repr(smart_matcher) == 'Regex("todo", smart_case=True)'
    assert compile("todo", case_sensitive=True).case_sensitive is True
    assert smart_matcher.smart_case is True
    text_res = search_text(smart_matcher, "zero\nTODO here\none\n", path="memory.txt", context=1)
    assert isinstance(text_res, SearchResults)
    assert [(r.kind, r.path, r.line_number, r.line) for r in text_res] == [
        ("before", "memory.txt", 1, "zero"),
        ("match", "memory.txt", 2, "TODO here"),
        ("after", "memory.txt", 3, "one")]
    path_res = search_path(smart_matcher, str(tmp_path / "src" / "app.py"), display_path="display.py")
    assert isinstance(path_res, SearchResults)
    assert [(r.kind, r.path, r.line_number, r.line, r.matches) for r in path_res] == [
        ("match", "display.py", 2, "TODO here", [(0, 4)])]
    assert path_res[0].asdict() == dict(kind="match", path="display.py", line_number=2,
        lnhash=path_res[0].lnhash, line="TODO here", matches=[(0, 4)])


def test_rgstr():
    res = rgstr("todo", "zero\nTODO here\none\n", smart_case=True, context=1)
    assert isinstance(res, SearchResults)
    assert [(r.kind, r.path, r.line_number, r.line) for r in res] == [
        ("before", "", 1, "zero"), ("match", "", 2, "TODO here"), ("after", "", 3, "one")]
    assert str(res[1]) == "2:TODO here"
    assert str(res[0]) == "1-zero"


def test_backreferences_and_lookaround(tmp_path):
    pattern = r"\b(\w+)\s+\1\b"
    text = "before\né é, foo foo\nfoo\nfoo\nafter\n"
    p = tmp_path/"echo_echo.txt"
    p.write_text(text)
    matcher = compile(pattern)
    assert matcher.finditer(text) == [(7, 12), (14, 21)]
    assert [(r.line_number, r.matches) for r in search_text(matcher, text)] == [(2, [(0, 5), (7, 14)])]
    assert [(r.line_number, r.matches) for r in search_path(matcher, p)] == [(2, [(0, 5), (7, 14)])]
    assert rg(pattern, p, count=True) == 2
    assert [b.source for b in rg(pattern, p, summary=True)] == [text.rstrip()]
    assert compile(r"(?<=é )é(?=,)").finditer(text) == [(10, 12)]
    assert compile(r"(?=.)").finditer("éλ") == [(0, 0), (2, 2)]
    assert [r.matches for r in rgstr(r"(?=$)", "é\n")] == [[(2, 2)]]
    assert [p.name for p in fd(r"^(\w+)_\1\.txt$", tmp_path)] == ["echo_echo.txt"]
    assert fd(root=tmp_path, path_re=r"(?<=echo_)echo") == [p]
    assert fd(root=tmp_path, skip_path_re=r"(?<=echo_)echo") == []
    sub = tmp_path/"skip_skip"
    sub.mkdir()
    (sub/"a.txt").write_text("foo foo")
    assert fd(root=tmp_path, skip_dir_re=r"^(\w+)_\1$") == [p]


def test_line_local_regexes_and_smart_case():
    for pattern in [r"foo\s+foo", r"foo[^x]+foo", r"(?s:foo.+foo)", r"foo(?=\s+foo)"]: assert rgstr(pattern, "foo\nfoo\n") == []
    assert [r.matches for r in rgstr(r"(?s:foo.*|bar)", "foo\nbar\n")] == [[(0, 3)], [(0, 3)]]
    assert compile(r"\Afoo\z").finditer("foo\nfoo\n") == [(0, 3), (4, 7)]
    assert compile(r"\Afoo\z").finditer("foo\r\n") == [(0, 3)]
    for text in ("foo\r\r\n", "foo\r"): assert not compile(r"\Afoo\z").is_match(text) and compile(r"\Afoo\z").finditer(text) == []
    assert [r.matches for r in rgstr(r"foo\s", "foo\r\r\n")] == [[(0, 4)]] and [r.matches for r in rgstr(r"foo$", "foo\r")] == [[(0, 3)]]
    empty = compile(r"\A\z")
    for text, spans in [("foo\n", []), ("", [(0, 0)]), ("\n", [(0, 0)]), ("foo\n\n", [(4, 4)])]:
        assert empty.finditer(text) == spans
        assert empty.is_match(text) == bool(spans)
    assert compile(r"(?P<UPPER>foo)\s+(?P=UPPER)", smart_case=True).is_match("FOO foo")
    assert compile(r"foo\S", smart_case=True).is_match("FOOx")
    assert compile("(?x)foo # UPPER comment", smart_case=True).is_match("FOO")
    assert not compile(r"foo[A-Z]", smart_case=True).is_match("FOOX")
    for pattern in [r"foo\nbar", r"foo\x0Dbar"]:
        with pytest.raises(ValueError, match="multiline=True"): compile(pattern)
    for pat in (r"^$", r".*", r"^", r"$", r"\bfoo\b"):
        buf, local = compile(pat), compile(r"(?=)" + pat)
        for text in ("", "\n", "\r\n", "foo\n", "foo\r\n", "foo\n\n", "foo\r\n\r\n", "foo\r\nbar\r\n"):
            assert buf.finditer(text) == local.finditer(text) and buf.is_match(text) == local.is_match(text)
    with pytest.raises(ValueError, match="position 1:"): compile("[")


def test_regex_runtime_errors(tmp_path):
    assert [r.matches for r in rgstr(r"(?<= )foo", "x"*1_500_000 + " foo")] == [[(1_500_001, 1_500_004)]]  # long line, hard pattern
    assert len(rgstr(r"(?<= )foo", ("x"*50_000 + "\n")*500 + " foo")) == 1  # many lines, one budget each
    pattern, text = r"(a|b|ab)*(?>c)", "ab"*26
    p = tmp_path/text
    p.mkdir()
    (tmp_path/(text+".txt")).write_text(text)
    for search in [lambda: compile(pattern).is_match(text), lambda: rgstr(pattern, text),
        lambda: fd(pattern, tmp_path), lambda: fd(root=tmp_path, path_re=pattern), lambda: fd(root=tmp_path, skip_dir_re=pattern)]:
        with pytest.raises(ValueError, match="backtrack"): search()


def write_nb(path, cells):
    nb = dict(cells=cells, metadata={}, nbformat=4, nbformat_minor=5)
    path.write_text(json.dumps(nb))

def _cell(cell_type, source, cid=None, outputs=None, metadata=None):
    c = dict(cell_type=cell_type, metadata=metadata or {}, source=source)
    if cell_type == "code":
        c["execution_count"] = None
        c["outputs"] = outputs or []
    if cid is not None: c["id"] = cid
    return c


def test_notebook_backreferences(tmp_path):
    from rgapi import nbrg
    p = tmp_path/"echo.ipynb"
    write_nb(p, [_cell("code", "é é\nfoo\nfoo\n", cid="c1")])
    assert nbrg(r"(\w+) \1", p)[0].matches[0].matches == [(0, 5)]
    assert nbrg(r"(foo)\s+\1", p) == []
    assert nbrg(r"(foo)\s+\1", p, multiline=True)[0].matches[0].matches == [(0, 7)]


def test_nbrg_cell_sources_and_prompt_replies(tmp_path):
    from rgapi import nbrg
    out = dict(output_type="display_data", data={"text/markdown": ["Answer:\n", "foo"]}, metadata={})
    write_nb(tmp_path / "nb.ipynb", [
        _cell("code", ["import os\n", "def foo():\n", "    return 1\n"], cid="c1",
            outputs=[dict(output_type="stream", name="stdout", text=["foo ran\n"])]),
        _cell("code", "print('hi')", cid="c2", outputs=[out]),
        _cell("markdown", ["# Title\n", "use foo here\n"], cid="m1"),
        _cell("code", "%%prompt\nQuestion?", cid="p1", metadata={"solveit_ai": True}, outputs=[out]),
    ])
    res = nbrg("foo", str(tmp_path))
    assert {c.cell_id for c in res} == {"c1", "m1", "p1"}
    prompt = next(c for c in res if c.cell_id == "p1")
    assert prompt.source == "%%prompt\nQuestion?\nAnswer:\nfoo"
    assert [m.line_number for m in prompt.matches] == [4]
    c1 = next(c for c in res if c.cell_id == "c1")
    assert c1.cell_type == "code" and c1.kind == "match"
    assert [m.line_number for m in c1.matches] == [2]
    assert c1.matches[0].line == "def foo():"
    assert c1.matches[0].matches == [(4, 7)]
    m1 = next(c for c in res if c.cell_id == "m1")
    assert m1.cell_type == "markdown"
    assert [m.line for m in m1.matches] == ["use foo here"]


def test_nbrg_string_source_and_missing_id(tmp_path):
    from rgapi import nbrg
    write_nb(tmp_path / "nb.ipynb", [_cell("code", "x = 1\nfoo = 2\n")])
    res = nbrg("foo", str(tmp_path))
    assert len(res) == 1
    assert res[0].cell_id == "0"
    assert res[0].matches[0].line == "foo = 2"
    assert res[0].matches[0].line_number == 2


def test_nbrg_multiple_matches_single_cell_appears_once(tmp_path):
    from rgapi import nbrg
    write_nb(tmp_path / "nb.ipynb", [
        _cell("code", ["foo = 1\n", "bar = 2\n", "baz = foo + foo\n"], cid="c1"),
    ])
    res = nbrg("foo", str(tmp_path))
    assert len(res) == 1                                     # cell appears once, not once per match
    assert [c.cell_id for c in res] == ["c1"]
    cell = res[0]
    assert [m.line_number for m in cell.matches] == [1, 3]   # both matching lines kept
    assert cell.matches[1].matches == [(6, 9), (12, 15)]     # two spans on the same line


def test_nbrg_cell_context(tmp_path):
    from rgapi import nbrg
    write_nb(tmp_path / "nb.ipynb", [
        _cell("code", ["a = 1\n"], cid="c0"),
        _cell("code", ["target = 2\n"], cid="c1"),
        _cell("code", ["b = 3\n"], cid="c2"),
        _cell("code", ["c = 4\n"], cid="c3"),
    ])
    res = nbrg("target", str(tmp_path), cell_context=1)
    kinds = {c.cell_id: c.kind for c in res}
    assert kinds == dict(c0="context", c1="match", c2="context")
    assert nbrg('target', tmp_path, cell_context=1, count=True)==1


def test_file_as_root_searches_just_that_file(tmp_path):
    (tmp_path / "a.txt").write_text("hello TODO world\nsecond TODO\n")
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "b.txt").write_text("TODO in sub\n")
    write_nb(tmp_path / "nb.ipynb", [_cell("code", ["read_csv(x)\n"], cid="c1")])
    af = tmp_path / "a.txt"
    assert [str(r) for r in rg("TODO", af)] == ["a.txt:1:hello TODO world", "a.txt:2:second TODO"]
    assert rg("TODO", af, paths=True) == [af]
    assert rg("TODO", af, count=True) == 2
    assert list(rg_iter("TODO", af)) == rg("TODO", af)
    assert fd(root=af) == [af]
    # explicit file is searched even when gitignored
    (tmp_path / ".gitignore").write_text("a.txt\n")
    assert rg("TODO", af, paths=True) == [af]
    from rgapi import nbrg
    assert [c.cell_id for c in nbrg("read_csv", str(tmp_path / "nb.ipynb"))] == ["c1"]
    with pytest.raises(Exception): rg("TODO", str(tmp_path / "nope.txt"))


def test_nbrg_warns_on_bad_json(tmp_path):
    from rgapi import nbrg, search_nb
    write_nb(tmp_path / "good.ipynb", [_cell("code", ["read_csv(x)\n"], cid="g1")])
    (tmp_path / "bad.ipynb").write_text("{not valid json")
    with pytest.warns(RuntimeWarning, match=r"bad\.ipynb: .* at line 1 column"): a = nbrg("read_csv", tmp_path)
    assert {c.cell_id for c in a} == {"g1"}
    with pytest.raises(ValueError, match=r"bad\.ipynb: "): search_nb("read_csv", tmp_path / "bad.ipynb")


def test_search_nb_single_and_asdict_str(tmp_path):
    from rgapi import search_nb
    p = tmp_path / "nb.ipynb"
    write_nb(p, [_cell("code", ["def foo():\n", "    return 1\n"], cid="c1")])
    res = search_nb("foo", p, display_path="nb.ipynb")
    assert len(res) == 1
    cell = res[0]
    assert str(cell) == "nb.ipynb:c1:def foo():¶    return 1"   # cell-oriented: whole cell, newlines joined
    d = cell.asdict()
    assert d["cell_id"] == "c1" and d["cell_type"] == "code" and d["kind"] == "match"
    assert d["matches"][0]["line"] == "def foo():"


def test_nbcell_str_truncates_and_escapes(tmp_path):
    from rgapi import search_nb
    p = tmp_path / "nb.ipynb"
    write_nb(p, [_cell("code", ["x = '" + "a" * 500 + "'  # foo\n"], cid="c1")])
    s = str(search_nb("foo", p, display_path="nb.ipynb")[0])
    assert "\n" not in s            # newlines joined to a single display line
    assert s.endswith("…")          # long cell is truncated
    assert s.startswith("nb.ipynb:c1:")
    assert str(search_nb("foo", p, display_path="nb.ipynb", maxlen=10)[0]) == "nb.ipynb:c1:x = 'aaaaa…"


def test_nbcell_str_anchors_at_first_match(tmp_path):
    from rgapi import search_nb
    p = tmp_path / "nb.ipynb"
    write_nb(p, [
        _cell("code", ["import os\n", "x = 1\n", "y = 2\n", "needle = 3\n", "z = 4\n"], cid="c1"),
        _cell("code", ["#| export\n", "a = 1\n", "b = 2\n", "needle here\n"], cid="c2"),
        _cell("code", ["needle first\n", "rest\n"], cid="c3"),
        _cell("code", ["#| export\n", "needle second\n"], cid="c4"),
    ])
    strs = {c.cell_id: str(c) for c in search_nb("needle", p, display_path="nb.ipynb")}
    assert strs["c1"] == "nb.ipynb:c1:…[L4]needle = 3¶z = 4"           # lines before the match elided
    assert strs["c2"] == "nb.ipynb:c2:#| export…[L4]needle here"        # leading directive line kept
    assert strs["c3"] == "nb.ipynb:c3:needle first¶rest"              # match on line 1: unchanged
    assert strs["c4"] == "nb.ipynb:c4:#| export¶needle second"        # nothing elided: no marker


def test_nbrg_nbdev_metadata(tmp_path):
    from rgapi import search_nb
    p = tmp_path / "nb.ipynb"
    write_nb(p, [
        _cell("code", ["a = 1\n", "b = 2\n", "c = 3\n", "needle = 4\n"], cid="c1",
            metadata={"nbdev": {"export": "true"}, "execution": {"note": "needle"}}),
        _cell("code", ["ctx = 1\n"], cid="c2", metadata={"nbdev": {"export": "utils", "eval": "false"}}),
        _cell("code", ["needle2 = 5\n"], cid="c3", metadata={"nbdev": None}),
        _cell("code", ["needle3 = 6\n"], cid="c4", metadata={"nbdev": {"export": True, "ignored": [1, 2]}}),
    ])
    res = {c.cell_id: c for c in search_nb("needle", p, display_path="nb.ipynb", cell_context=1)}
    assert res["c1"].nbdev == {"export": "true"} and res["c1"].asdict()["nbdev"] == {"export": "true"}
    assert str(res["c1"]) == "nb.ipynb:c1[export]:…[L4]needle = 4"
    assert res["c2"].kind == "context" and str(res["c2"]) == "nb.ipynb:c2[eval=false export=utils]-ctx = 1"
    assert res["c3"].nbdev == {} and str(res["c3"]) == "nb.ipynb:c3:needle2 = 5"
    assert res["c4"].nbdev == {"export": "true"} and str(res["c4"]) == "nb.ipynb:c4[export]:needle3 = 6"

def test_max_results_and_count(tmp_path):
    from rgapi import nbrg
    make_tree(tmp_path)
    (tmp_path / "src" / "more.py").write_text("TODO one\nplain\nTODO two\n")
    res = rg("TODO", str(tmp_path), max_results=2)
    assert [r.kind for r in res] == ["match", "match"]
    assert len(rg("TODO", str(tmp_path))) == 3
    assert rg("TODO", str(tmp_path), count="file") == {"src/app.py": 1, "src/more.py": 2}
    # context lines ride along with kept matches only
    ctx = rg("TODO", str(tmp_path), context=1, max_results=1)
    assert [r.kind for r in ctx].count("match") == 1
    capped = rg("TODO", str(tmp_path), paths=True, max_results=1)
    assert len(capped) == 1 and capped[0] in (tmp_path/"src/app.py", tmp_path/"src/more.py")
    assert capped.stop_reason == "max_results"
    try: rg("TODO", str(tmp_path), count=True, max_results=1)
    except AssertionError as e: assert "mutually exclusive" in str(e)
    else: assert False

    write_nb(tmp_path / "nb.ipynb", [
        _cell("code", ["foo = 1\n"], cid="c1"),
        _cell("code", ["foo = 2\n"], cid="c2"),
        _cell("code", ["foo = 3\n"], cid="c3"),
    ])
    assert [c.cell_id for c in nbrg("foo", str(tmp_path), max_results=2)] == ["c1", "c2"]
    assert nbrg("foo", str(tmp_path), count=True) == 3
    try: nbrg("foo", str(tmp_path), max_reslts=2)
    except TypeError as e: assert "max_reslts" in str(e)
    else: assert False


def test_pathresults_and_stop_reason(tmp_path):
    make_tree(tmp_path)
    (tmp_path / "more.py").write_text("TODO one\nTODO two\n")
    found = fd(root=tmp_path)
    assert type(found) is PathResults and isinstance(found, list)
    assert found.complete and found.stop_reason is None
    assert str(found) == "\n".join(p.relative_to(tmp_path).as_posix() for p in found)
    assert found[:1].root == found.root and list(found[:1]) == [found[0]]
    assert type(rg("TODO", tmp_path, paths=True)) is PathResults

    full = rg("TODO", tmp_path)
    assert full.complete and full.stop_reason is None and len(full) == 3
    res = rg("TODO", tmp_path, max_results=1)
    assert res.stop_reason == "max_results" and not res.complete
    ps = rg("TODO", tmp_path, paths=True, max_results=1)
    assert ps.stop_reason == "max_results" and len(ps) == 1

    res = rg("TODO", tmp_path, timeout_ms=10_000)
    assert res.stop_reason is None and sorted(map(str, res)) == sorted(map(str, full))
    assert rg("TODO", tmp_path, timeout_ms=0).stop_reason == "timeout"
    ps = rg("TODO", tmp_path, paths=True, timeout_ms=10_000)
    assert ps.complete and sorted(ps) == sorted(rg("TODO", tmp_path, paths=True))
    with pytest.raises(AssertionError): rg("TODO", tmp_path, count=True, timeout_ms=1)

    timed = fd(root=tmp_path, timeout_ms=10_000)
    assert timed.complete and sorted(timed) == sorted(found)
    assert fd(root=tmp_path, timeout_ms=0).stop_reason == "timeout"

    stream = fd_iter(root=tmp_path)
    assert iter(stream) is stream
    got = sorted(stream)
    assert got == sorted(found) and got[0].stat().st_mtime > 0


def test_nbrg_stop_reason(tmp_path):
    from rgapi import NbResults, nbrg
    write_nb(tmp_path / "nb.ipynb", [_cell("code", "foo a\n"), _cell("code", "foo b\n")])
    res = nbrg("foo", str(tmp_path))
    assert type(res) is NbResults and res.complete and res.stop_reason is None
    res = nbrg("foo", str(tmp_path), max_results=1)
    assert res.stop_reason == "max_results" and not res.complete and len(res) == 1
    assert nbrg("foo", str(tmp_path), timeout_ms=10_000).complete
    assert nbrg("foo", str(tmp_path), timeout_ms=0).stop_reason == "timeout"
    with pytest.raises(AssertionError): nbrg("foo", str(tmp_path), count=True, timeout_ms=1)


def test_nbrg_paths(tmp_path):
    from rgapi import PathResults, nbrg
    write_nb(tmp_path / "a.ipynb", [_cell("code", "foo = 1\n"), _cell("markdown", "foo again\n")])
    write_nb(tmp_path / "b.ipynb", [_cell("code", "foo = 2\n")])
    write_nb(tmp_path / "c.ipynb", [_cell("code", "bar\n")])
    res = nbrg("foo", str(tmp_path), paths=True)
    assert type(res) is PathResults and isinstance(res[0], Path)
    assert sorted(res) == [tmp_path/"a.ipynb", tmp_path/"b.ipynb"] and res.complete
    assert sorted(nbrg("foo", str(tmp_path), paths=True, max_results=2)) == [tmp_path/"a.ipynb", tmp_path/"b.ipynb"]
    assert nbrg("foo", str(tmp_path), paths=True, max_results=2).stop_reason is None
    capped = nbrg("foo", str(tmp_path), paths=True, max_results=1)
    assert len(capped) == 1 and capped.stop_reason == "max_results"
    with pytest.raises(AssertionError): nbrg("foo", str(tmp_path), paths=True, count=True)


def test_rg_paths_cap_semantics(tmp_path):
    (tmp_path / "one.txt").write_text("needle\nneedle\n")
    (tmp_path / "two.txt").write_text("needle\n")
    exact = rg("needle", str(tmp_path), paths=True, max_results=2, context=1)
    assert sorted(exact) == [tmp_path/"one.txt", tmp_path/"two.txt"] and exact.stop_reason is None
    assert rg("needle", str(tmp_path), paths=True, max_results=1).stop_reason == "max_results"
    exact_t = rg("needle", str(tmp_path), paths=True, max_results=2, timeout_ms=10_000)
    assert sorted(exact_t) == [tmp_path/"one.txt", tmp_path/"two.txt"] and exact_t.stop_reason is None


def test_paths_and_ls(tmp_path):
    import rgapi
    from rgapi import ls
    make_tree(tmp_path)
    found = fd(root=tmp_path)
    e = next(p for p in found if p.name == "app.py")
    assert isinstance(e, Path) and e.is_absolute()
    st = e.stat()
    assert e.read_text() == "alpha\nTODO here\nomega\n"
    assert isinstance(rg("TODO", tmp_path, paths=True)[0], Path)

    r = repr(found)                                           # long format by default
    line = next(l for l in r.splitlines() if l.endswith("src/app.py"))
    assert line.startswith("-") and str(st.st_size) in line
    assert "src/app.py" in str(found) and str(tmp_path) not in str(found)
    assert "?" in repr(PathResults([tmp_path/"nope.txt"], root=tmp_path))

    pr = PathResults((tmp_path/f"f{i}" for i in range(rgapi.MAX_REPR + 50)), root=tmp_path)
    r = repr(pr)
    assert len(r.splitlines()) == rgapi.MAX_REPR + 1 and "50 more" in r
    pr.stop_reason = "timeout"
    assert "timeout" in repr(pr)

    res = ls(tmp_path)
    assert type(res) is PathResults and list(res) == sorted(res)
    assert tmp_path/"src" in res and tmp_path/"ignored.txt" in res
    assert tmp_path/"src/app.py" not in res and tmp_path/".hidden" not in res
    assert tmp_path/".hidden" in ls(tmp_path, hidden=True)
    (tmp_path/"srclink").symlink_to(tmp_path/"src", target_is_directory=True)
    assert tmp_path/"srclink/app.py" in ls(tmp_path/"srclink")


def test_list_roots(tmp_path):
    from rgapi import ls, nbrg
    src, tests = tmp_path/"src", tmp_path/"tests"
    (src/"deep").mkdir(parents=True)
    tests.mkdir()
    for p in (src/"app.py", src/"deep/x.py", tests/"t.py"): p.write_text("TODO\n")
    (tests/"n.ipynb").write_text(json.dumps({"cells": [dict(cell_type="code", id="c1", source="TODO")]}))
    labels = lambda res: sorted(r.path for r in res)
    assert labels(rg("TODO", [src, tests])) == ["src/app.py", "src/deep/x.py", "tests/n.ipynb", "tests/t.py"]
    assert labels(rg("TODO", [src])) == labels(rg("TODO", src)) == ["app.py", "deep/x.py"]
    assert labels(rg("TODO", [src/"app.py", tests], ext="py")) == ["src/app.py", "tests/t.py"]
    assert labels(rg("TODO", [src, tests], path_re="^src/", skip_dir="deep")) == ["src/app.py"]
    assert rg("TODO", [tmp_path, src, src], count=True) == rg("TODO", tmp_path, count=True)
    found = fd(root=[src, tests])
    assert set(found) == set(rg("TODO", [src, tests], paths=True)) == {src/"app.py", src/"deep/x.py", tests/"n.ipynb", tests/"t.py"}
    assert "tests/t.py" in str(found)
    assert [c.path for c in nbrg("TODO", [src, tests])] == ["tests/n.ipynb"]
    (tmp_path/"srclink").symlink_to(src, target_is_directory=True)
    assert {tmp_path/"srclink/app.py", tests/"t.py"} <= set(ls([tmp_path/"srclink", tests]))


def test_file_root_ignores_siblings_and_depth_cap_permissions(tmp_path):
    f = tmp_path / "f.txt"
    f.write_text("hello x\n")
    (tmp_path / ".gitignore").write_text("f.txt\n.hid.txt\n")
    hid = tmp_path / ".hid.txt"
    hid.write_text("hello x\n")
    locked = tmp_path / "locked"
    locked.mkdir()
    (locked / "g.txt").write_text("x\n")
    locked.chmod(0o000)
    try:
        assert [r.path for r in rg("x", f)] == ["f.txt"]          # sibling perms irrelevant to file root
        assert [r.path for r in rg("x", hid)] == [".hid.txt"]     # hidden+ignored file root still searched
        assert list(fd(root=f)) == [f]
        assert fd(root=f)[0].stat().st_size == 8
        got = sorted({r.path for r in rg("x", tmp_path, max_depth=1, ignore=False, hidden=True)})
        assert got == [".gitignore", ".hid.txt", "f.txt"]                       # depth-cap dir skipped silently
        assert list(fd(root=tmp_path, max_depth=1, ignore=False)) == [f]
        with pytest.warns(RuntimeWarning, match="locked: Permission denied"):
            assert not rg("x", tmp_path, max_depth=2)              # cap above the dir: descent needed, so it's reported
    finally: locked.chmod(0o755)

def test_unreadable_paths_warn_and_walks_continue(tmp_path):
    from fastcore.aio import run_sync
    from rgapi import nbrg, rga, rga_iter
    (tmp_path / "a.txt").write_text("x\n")
    write_nb(tmp_path / "a.ipynb", [_cell("code", ["x\n"], cid="c1")])
    secret = tmp_path / "secret.ipynb"
    write_nb(secret, [_cell("code", ["x\n"], cid="c2")])
    locked = tmp_path / "locked"
    locked.mkdir()
    (locked / "b.txt").write_text("x\n")
    def walk(f):
        "`f()`'s results, and the names of the paths it warned it skipped"
        with pytest.warns(RuntimeWarning) as caught: res = f()
        return res, sorted(Path(str(w.message).partition(": ")[0]).name for w in caught)
    async def listed(it): return [r async for r in it]
    searches = [lambda: rg("x", tmp_path), lambda: list(rg_iter("x", tmp_path)), lambda: run_sync(rga("x", tmp_path)),
        lambda: run_sync(listed(rga_iter("x", tmp_path))), lambda: rg("x", tmp_path, summary=True)]
    secret.chmod(0o000)
    locked.chmod(0o000)
    try:
        for search in searches:
            res, skipped = walk(search)
            assert sorted({r.path for r in res}) == ["a.ipynb", "a.txt"] and skipped == ["locked", "secret.ipynb"]
        res, skipped = walk(lambda: nbrg("x", tmp_path))
        assert [c.cell_id for c in res] == ["c1"] and skipped == ["locked", "secret.ipynb"]
        res, skipped = walk(lambda: fd(root=tmp_path))                 # discovery reads no files, so only the dir is skipped
        assert sorted(p.name for p in res) == ["a.ipynb", "a.txt", "secret.ipynb"] and skipped == ["locked"]
    finally:
        secret.chmod(0o644)
        locked.chmod(0o755)

def test_symlink_link_target_and_show_target(tmp_path):
    (tmp_path / "real").mkdir()
    (tmp_path / "f.txt").write_text("x\n")
    (tmp_path / "lnk").symlink_to("real")
    found = fd(root=tmp_path, files=True, dirs=True, show_target=True)
    link = next(p for p in found if p.name == "lnk")
    assert link.readlink() == Path("real") and link.is_symlink()
    assert "lnk -> real" in repr(found)
    assert "->" not in repr(fd(root=tmp_path, files=True, dirs=True))


def test_nbrg_multiline(tmp_path):
    import pytest
    from rgapi import nbrg
    write_nb(tmp_path / "nb.ipynb", [
        _cell("code", ["#| export\n", "import os\n"], cid="c1"),
        _cell("code", ["import os\n", "#| export\n"], cid="c2"),
    ])
    with pytest.raises(ValueError): nbrg(r"export\nimport", str(tmp_path))
    res = nbrg(r"export\nimport", str(tmp_path), multiline=True)
    assert [c.cell_id for c in res] == ["c1"]
    m, = res[0].matches
    assert m.line_number == 1 and "export" in m.line and "import" in m.line
    assert nbrg(r"^import", str(tmp_path), multiline=True, count=True) == 2   # ^ still means line start


def test_line_anchor_spans(tmp_path):
    "`$` anchors at line end in match spans, for LF and CRLF lines. `count=True` sums those spans."
    (tmp_path/"a.txt").write_text("foo\nbar foo\nfoo bar\nlast foo")
    assert sorted((r.line_number, r.matches) for r in rg(r"foo$", tmp_path)) == [(1, [(0, 3)]), (2, [(4, 7)]), (4, [(5, 8)])]
    assert rg(r"foo$", tmp_path, count=True) == 3
    assert [r.matches for r in rgstr(r"foo$", "foo\nbar foo")] == [[(0, 3)], [(4, 7)]]
    (tmp_path/"crlf.txt").write_bytes(b"foo\r\nbar foo\r\n")
    assert sorted((r.line_number, r.line, r.matches) for r in rg(r"foo$", tmp_path/"crlf.txt")) == [(1, "foo", [(0, 3)]), (2, "bar foo", [(4, 7)])]
    assert [r.matches for r in rgstr(r".*", "foo\nbar\n")] == [[(0, 3)], [(0, 3)]]
    assert rg(r"^", tmp_path/"a.txt", count=True) == 4 and rg(r"$", tmp_path/"a.txt", count=True) == 4
