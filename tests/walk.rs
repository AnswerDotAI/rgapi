use std::fs;
#[cfg(unix)] use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use rgapi::{FindOptions, WalkOptions, find, find_entries, find_paths, is_ignored};

#[test]
fn globs_match_names_or_root_relative_components() {
    let dir = Tmp::new("glob-test");
    for rel in ["src/app.py", "src/app.rs", "src/deep/app.py", "other/src/app.py", "src/tests/app.py"] { dir.put(rel, ""); }
    let run = |glob: &str, dirs: bool| {
        let opts = FindOptions { walk: WalkOptions { roots: vec![dir.0.clone()], includes: vec![glob.into()], ignore: false, ..Default::default() }, dirs,
            ..Default::default() };
        find(&opts).unwrap()
    };
    for (glob, dirs, yes, no) in [
        ("*.py", false, "src/deep/app.py", "src/app.rs"), ("src/*", false, "src/app.py", "src/deep/app.py"),
        ("src/**", false, "src/deep/app.py", "other/src/app.py"), ("tests", true, "src/tests", "src/tests/app.py"),
    ] {
        let got = run(glob, dirs);
        assert!(got.contains(&PathBuf::from(yes)), "{glob}: missing {yes} in {got:?}");
        assert!(!got.contains(&PathBuf::from(no)), "{glob}: unexpected {no} in {got:?}");
    }
}

#[test]
fn flat_paths_obey_pruning_even_without_a_walk() {
    let filters = rgapi::PathFilters::new(&WalkOptions { includes: vec!["*.py".into()], excludes: vec!["vendor".into()], skip_dirs: vec!["src/build".into()],
        skip_dir_re: Some("^gen$".into()), ..Default::default() }).unwrap();
    for path in ["pkg/vendor/app.py", "src/build/deep/app.py", "gen/sub/app.py", "src/app.rs"] {
        assert!(!filters.match_path(path.as_ref()).unwrap(), "{path}");
    }
    assert!(filters.match_path("pkg/src/build/app.py".as_ref()).unwrap());
}

#[test]
fn collect_timeout_honors_deadline() {
    let dir = Tmp::new("timeout-test");
    dir.put("a.txt", "hi");
    let opts = FindOptions { walk: WalkOptions { roots: vec![dir.0.clone()], ignore: false, ..Default::default() }, ..Default::default() };
    let (got, timed_out) = rgapi::find_iter(&opts).unwrap().collect_timeout(None).unwrap();
    assert_eq!(got, vec![PathBuf::from("a.txt")]);
    assert!(!timed_out);
    let (got, timed_out) = rgapi::find_iter(&opts).unwrap().collect_timeout(Some(0)).unwrap();
    assert!(got.is_empty() && timed_out);
}

#[test]
#[cfg(unix)]
fn permission_denied_is_distinguished_from_other_errors() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Tmp::new("perm-test");
    fs::create_dir_all(dir.p("locked")).unwrap();
    symlink(dir.p("locked/child"), dir.p("link_locked")).unwrap();
    fs::set_permissions(dir.p("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let opts = |r, follow_links| FindOptions { walk: WalkOptions { roots: vec![r], ignore: false, follow_links, ..Default::default() }, ..Default::default() };
    let walk = fs::read_dir(dir.p("locked")).is_err().then(|| {
        (rgapi::find_iter(&opts(dir.0.clone(), true)).map(|it| it.collect::<Vec<_>>()),
            rgapi::find_iter(&opts(dir.0.clone(), true)).and_then(|it| it.skip_denied().collect_timeout(Some(5_000))),
            rgapi::find_iter(&opts(dir.p("locked/child"), false)).err(), rgapi::resolve_roots(&opts(dir.p("locked/child"), false).walk, true, false).err())
    });
    let _ = fs::set_permissions(dir.p("locked"), fs::Permissions::from_mode(0o755));
    if let Some((res, skipped, root_err, canon_err)) = walk {
        let errs = res.unwrap();
        for p in ["locked", "link_locked"] {
            assert!(errs.iter().any(|r| matches!(r, Err(e) if e.is_skipped() && e.is_permission_denied() && e.path() == Some(dir.p(p).as_path()))));
        }
        assert!(!skipped.unwrap().1);
        for e in [root_err.unwrap(), canon_err.unwrap()] { assert!(e.is_permission_denied() && e.path() == Some(dir.p("locked/child").as_path())); }
    }
    let err = rgapi::find_iter(&opts(dir.p("missing"), false)).err().unwrap();
    assert!(!err.is_permission_denied() && err.path() == Some(dir.p("missing").as_path()));
}

struct Tmp(PathBuf);
impl Drop for Tmp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
impl Tmp {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("rgapi-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        Self(p)
    }
    fn p(&self, rel: &str) -> PathBuf { self.0.join(rel) }
    fn put(&self, rel: &str, text: &str) {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
}

#[test]
fn is_ignored_rules_nesting_and_symlinks() {
    let t = Tmp::new("ignore-test");
    for d in ["repo/.git", "repo/nested/.git", "repo/dir", "repo/src", "ext/.git", "no_ign"] { fs::create_dir_all(t.p(d)).unwrap(); }
    for (f, body) in [
        ("repo/.gitignore", "ignored.rs\n*.toml\nnested/\nlinks/\ndir_link/\ndir/\n"), ("repo/.rgignore", "rg_skip.rs\n"), ("repo/.hidden/lib.rs", ""),
        ("nogit/.ignore", "ignored_dir/\n"), ("nogit/ignored_dir/.ignore", "*.tmp\n"),
    ] { t.put(f, body); }
    for p in ["repo/rg_skip.rs", "repo/src/../a.toml", "repo/dir", "repo/nested", "nogit/ignored_dir/lib.rs"] { assert!(is_ignored(&t.p(p)).unwrap(), "{p}"); }
    for p in ["repo/.hidden/lib.rs", "repo/nested/a.toml", "nogit/keep/lib.rs"] { assert!(!is_ignored(&t.p(p)).unwrap(), "{p}"); }
    #[cfg(unix)]
    {
        for (a, b) in [("repo", "repo_link"), ("ext", "repo/links"), ("repo/dir", "repo/dir_link"), ("repo/src", "no_ign/link_src")] {
            symlink(t.p(a), t.p(b)).unwrap();
        }
        for p in ["repo_link/ignored.rs", "repo/links/lib.rs"] { assert!(is_ignored(&t.p(p)).unwrap(), "{p}"); }
        for p in ["repo/dir_link", "no_ign/link_src/ignored.rs"] { assert!(!is_ignored(&t.p(p)).unwrap(), "{p}"); }
        t.put("no_ign/.gitignore", "*.log\n");
        assert!(!is_ignored(&t.p("no_ign/link_src/ignored.rs")).unwrap());
    }
}

#[test]
#[cfg(unix)]
fn find_paths_links_and_walk_root_links() {
    let t = Tmp::new("links-test");
    t.put("src/lib.rs", "");
    t.put(".gitignore", "ign_link\n");
    for (a, b) in [("src/lib.rs", "src/file_link.rs"), ("src/lib.rs", "ign_link"), ("src/missing.rs", "src/dangling.rs"), ("src", "root_link")] {
        symlink(t.p(a), t.p(b)).unwrap();
    }
    let opts = |roots| FindOptions { walk: WalkOptions { roots, exts: vec!["rs".into()], ignore: false, ..Default::default() }, links: false,
        walk_root_links: true, ..Default::default() };
    assert_eq!(find_paths(&opts(vec![t.p("root_link")])).unwrap(), vec![t.p("root_link/lib.rs")]);
    assert!(find_paths(&opts(vec![t.p("src/file_link.rs"), t.p("src/dangling.rs")])).unwrap().is_empty());
    let run = |roots, ignore, follow_links, min_depth| {
        find_entries(&FindOptions { walk: WalkOptions { roots, ignore, follow_links, min_depth, ..Default::default() }, dirs: true, ..Default::default() })
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    let at = |es: &[rgapi::FindEntry], r: &str| es.iter().filter(|e| e.rel == Path::new(r)).map(|e| (e.path == t.p(r), e.file_type)).collect::<Vec<_>>();
    let es = run(vec![t.0.clone(), t.p("src/file_link.rs"), t.p("ign_link")], true, false, None);
    assert!(matches!(at(&es, "src/file_link.rs").as_slice(), [(true, ft)] if ft.is_symlink()) && at(&es, "ign_link").len() == 1);
    assert!(at(&es, "src")[0].1.is_dir() && at(&es, "src/lib.rs")[0].1.is_file());
    assert_eq!(at(&run(vec![t.0.clone(), t.p("src/file_link.rs")], false, false, Some(1)), "src/file_link.rs").len(), 1);
    assert!(run(vec![t.p("src/dangling.rs")], false, true, Some(1)).is_empty());
    for min in [None, Some(2)] {
        assert!(matches!(at(&run(vec![t.0.clone(), t.p("src/dangling.rs")], false, true, min), "src/dangling.rs").as_slice(), [(true, ft)] if ft.is_symlink()));
    }
}

#[test]
fn skip_skipped_ignores_non_permission_skipped_errors() {
    let t = Tmp::new("skip-skipped-test");
    t.put("bad.ipynb", "{not json");
    t.put("good.ipynb", r#"{"cells":[{"id":"c1","source":"hit"}]}"#);
    let opts =
        rgapi::NbOptions { walk: WalkOptions { roots: vec![t.0.clone()], ignore: false, ..Default::default() }, pattern: "hit".into(), ..Default::default() };
    let err = rgapi::nb_iter(&opts).unwrap().skip_denied().collect_timeout(None).err().unwrap();
    assert!(err.is_skipped() && !err.is_permission_denied() && err.path() == Some(t.p("bad.ipynb").canonicalize().unwrap().as_path()));
    let (cells, timed_out) = rgapi::nb_iter(&opts).unwrap().skip_skipped().collect_timeout(None).unwrap();
    assert!(!timed_out && cells.len() == 1 && cells[0].path == "good.ipynb");
}
