//! Checks `noxa_gocompat_filepath` against values that come from running Go
//! 1.27.5 on linux/amd64.

use noxa_gocompat_filepath::{base, clean, dir};

/// A path, then `filepath.Clean`, `filepath.Dir` and `filepath.Base` of it.
#[test]
fn clean_dir_and_base_like_go() {
    for (path, want_clean, want_dir, want_base) in [
        ("", ".", ".", "."),
        (".", ".", ".", "."),
        ("..", "..", ".", ".."),
        ("/", "/", "/", "/"),
        ("//", "/", "/", "/"),
        ("a", "a", ".", "a"),
        ("a/", "a", "a", "a"),
        ("a/b", "a/b", "a", "b"),
        ("a/b/", "a/b", "a/b", "b"),
        ("a//b", "a/b", "a", "b"),
        ("/a", "/a", "/", "a"),
        ("/a/", "/a", "/a", "a"),
        ("/a/b", "/a/b", "/a", "b"),
        ("./a", "a", ".", "a"),
        ("./a/./b", "a/b", "a", "b"),
        ("a/..", ".", "a", ".."),
        ("a/../b", "b", ".", "b"),
        ("a/b/../c", "a/c", "a", "c"),
        ("../a", "../a", "..", "a"),
        ("../../a", "../../a", "../..", "a"),
        ("a/../../b", "../b", "..", "b"),
        ("/..", "/", "/", ".."),
        ("/../a", "/a", "/", "a"),
        ("/a/../..", "/", "/", ".."),
        ("x/missing/../k", "x/k", "x", "k"),
        ("c/d/", "c/d", "c/d", "d"),
        ("z//k", "z/k", "z", "k"),
        ("./q/./k", "q/k", "q", "k"),
        ("a/./", "a", "a", "."),
        ("a/b/..", "a", "a/b", ".."),
        ("a/b/../", "a", "a", ".."),
        ("...", "...", ".", "..."),
        ("a/.../b", "a/.../b", "a/...", "b"),
        (".a", ".a", ".", ".a"),
        ("a b/c", "a b/c", "a b", "c"),
        ("ü/é/", "ü/é", "ü/é", "é"),
        ("///a///b///", "/a/b", "/a/b", "b"),
    ] {
        assert_eq!(clean(path), want_clean, "Clean({path:?})");
        assert_eq!(dir(path), want_dir, "Dir({path:?})");
        assert_eq!(base(path), want_base, "Base({path:?})");
    }
}
