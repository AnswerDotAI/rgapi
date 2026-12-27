use std::fs;
#[cfg(unix)] use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rgapi::{FindOptions, StreamIter, WalkOptions, find, find_paths, is_ignored};

#[test]
fn cancel_and_join_drains_full_channel_and_waits_for_worker() {
    let (tx, rx) = mpsc::sync_channel(1);
    let (started, ready) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = done.clone();
    let worker = thread::spawn(move || {
        tx.send(Ok(1)).unwrap();
        started.send(()).unwrap();
        // This blocks while the channel is full; close must drain, not just join.
        tx.send(Ok(2)).unwrap();
        assert!(worker_cancel.load(Ordering::Acquire));
        worker_done.store(true, Ordering::Release);
    });
    ready.recv().unwrap();
    StreamIter::new(rx, cancel.clone(), Some(worker)).cancel_and_join().unwrap();
    assert!(cancel.load(Ordering::Acquire));
    assert!(done.load(Ordering::Acquire));
}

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

fn iter_of(items: Vec<u32>, delay_ms: u64) -> StreamIter<u32> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn(move || {
        for i in items { thread::sleep(Duration::from_millis(delay_ms)); if tx.send(Ok(i)).is_err() { return; } }
    });
    StreamIter::new(rx, cancel, Some(worker))
}

#[test]
fn collect_timeout_honors_deadline() {
    let (got, timed_out) = iter_of(vec![1, 2, 3], 0).collect_timeout(None).unwrap();
    assert_eq!(got, vec![1, 2, 3]);
    assert!(!timed_out);

    let (got, timed_out) = iter_of(vec![1, 2, 3], 0).collect_timeout(Some(60_000)).unwrap();
    assert_eq!(got, vec![1, 2, 3]);
    assert!(!timed_out);

    let (got, timed_out) = iter_of(vec![1, 2, 3], 50).collect_timeout(Some(0)).unwrap();
    assert!(got.is_empty());
    assert!(timed_out);

    let (got, timed_out) = iter_of(vec![1, 2, 3], 200).collect_timeout(Some(20)).unwrap();
    assert!(got.is_empty());
    assert!(timed_out);
}

#[test]
#[cfg(unix)]
fn permission_denied_is_distinguished_from_other_errors() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Tmp::new("perm-test");
    fs::create_dir_all(dir.p("locked")).unwrap();
    fs::set_permissions(dir.p("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let opts = |r| FindOptions { walk: WalkOptions { roots: vec![r], ignore: false, ..Default::default() }, ..Default::default() };
    let walk = fs::read_dir(dir.p("locked")).is_err().then(|| {
        (rgapi::find_iter(&opts(dir.0.clone())).map(|it| it.collect::<Vec<_>>()),
            rgapi::find_iter(&opts(dir.0.clone())).and_then(|it| it.skip_denied().collect_timeout(Some(5_000))),
            rgapi::find_iter(&opts(dir.p("locked/child"))).err())
    });
    let _ = fs::set_permissions(dir.p("locked"), fs::Permissions::from_mode(0o755));
    if let Some((res, skipped, root_err)) = walk {
        assert!(res.unwrap().iter().any(|r| matches!(r, Err(e) if e.is_skipped() && e.is_permission_denied())));
        assert!(!skipped.unwrap().1);
        let root_err = root_err.unwrap();
        assert!(root_err.is_permission_denied() && root_err.to_string().contains("locked/child"));
    }
    let err = rgapi::find_iter(&opts(dir.p("missing"))).err().unwrap();
    assert!(!err.is_permission_denied() && err.to_string().contains("missing"));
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
    for (a, b) in [("src/lib.rs", "src/file_link.rs"), ("src/missing.rs", "src/dangling.rs"), ("src", "root_link")] { symlink(t.p(a), t.p(b)).unwrap(); }
    let opts = |roots| FindOptions { walk: WalkOptions { roots, exts: vec!["rs".into()], ignore: false, ..Default::default() }, links: false,
        walk_root_links: true, ..Default::default() };
    assert_eq!(find_paths(&opts(vec![t.p("root_link")])).unwrap(), vec![t.p("root_link/lib.rs")]);
    assert!(find_paths(&opts(vec![t.p("src/file_link.rs"), t.p("src/dangling.rs")])).unwrap().is_empty());
}
