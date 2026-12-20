//! The runner may expose TEMP as an 8.3 alias. Use the same resolved path
//! a native folder grant supplies, keeping the non-redirect rule under test.
pub fn tempdir() -> std::io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir())?)
}
