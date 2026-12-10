//! Management mints the same credentials in TypeScript; `packages/management/test/runner.test.ts` checks this vector.

#[test]
fn credentials_match_managements() {
    assert_eq!(
        chunk_runner::credential(b"chunk-runner-test-key", "env_0123456789abcdef01234567"),
        "runner/v1/env_0123456789abcdef01234567/4b01a07e138600e332330d421904a2b5bd1875779ae0684741e7c29b7c6b3e8f"
    );
}
