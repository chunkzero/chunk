use super::*;

#[test]
fn invocation_requires_a_module_identifier_and_literal_path() {
    assert!(syn::parse_str::<Invocation>("v26_4, \"data/26.4.1\"").is_ok());
    assert!(syn::parse_str::<Invocation>("26_4, \"data/26.4.1\"").is_err());
    assert!(syn::parse_str::<Invocation>("v26_4, path").is_err());
    assert!(syn::parse_str::<Invocation>("v26_4, \"data/26.4.1\", extra").is_err());
}
