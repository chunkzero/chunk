use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Function, FunctionKind, deployment::ascii_identifier};

const MAX_ROUTES: usize = 128;
const MAX_PATH_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Options,
}

impl HttpMethod {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Options => "OPTIONS",
        }
    }

    /// The method `name` names, in uppercase.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Get, Self::Post, Self::Put, Self::Patch, Self::Delete, Self::Options]
            .into_iter()
            .find(|method| method.as_str() == name)
    }
}

/// An HTTP endpoint of the environment. A path segment that begins with `:` matches any one segment and names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpRoute {
    pub method: HttpMethod,
    pub path: String,
}

/// What a request's method and path match.
#[derive(Debug, PartialEq, Eq)]
pub enum HttpMatch<'a> {
    /// The route `name`, with the decoded value of each segment its path names.
    Route {
        name: &'a str,
        params: Vec<(&'a str, String)>,
    },
    /// Routes at the path that take only these methods.
    Methods(BTreeSet<HttpMethod>),
    None,
}

/// The path of the action HTTP route `name` runs.
#[must_use]
pub fn http_function(name: &str) -> String {
    format!("http/{name}")
}

/// Matches a request against `routes`. Where several match, the one whose first differing segment is literal wins. `HEAD`
/// takes the route of `GET`.
#[must_use]
pub fn match_http<'a>(routes: &'a BTreeMap<String, HttpRoute>, method: &str, path: &str) -> HttpMatch<'a> {
    let method = if method == "HEAD" { "GET" } else { method };
    let Some(segments) = segments(path).map(decode).collect::<Option<Vec<_>>>() else { return HttpMatch::None };
    let mut methods = BTreeSet::new();
    let mut matching = Vec::new();
    for (name, route) in routes {
        let Some(params) = params(&route.path, &segments) else { continue };
        methods.insert(route.method);
        if route.method.as_str() == method {
            let named: Vec<_> = self::segments(&route.path).map(|segment| segment.starts_with(':')).collect();
            matching.push((named, name, params));
        }
    }
    match matching.into_iter().min() {
        Some((_, name, params)) => HttpMatch::Route { name, params },
        None if methods.is_empty() => HttpMatch::None,
        None => HttpMatch::Methods(methods),
    }
}

fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.strip_prefix('/').unwrap_or(path).split('/')
}

fn params<'a>(pattern: &'a str, path: &[String]) -> Option<Vec<(&'a str, String)>> {
    let mut params = Vec::new();
    let mut rest = path.iter();
    for expected in segments(pattern) {
        let actual = rest.next()?;
        match expected.strip_prefix(':') {
            Some(name) if !actual.is_empty() => params.push((name, actual.clone())),
            None if expected == actual => {}
            _ => return None,
        }
    }
    rest.next().is_none().then_some(params)
}

/// Decodes a path segment's percent escapes, or `None` for a malformed one.
fn decode(segment: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(segment.len());
    let mut rest = segment.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let mut digit = || char::from(rest.next()?).to_digit(16);
            bytes.push(u8::try_from(digit()? * 16 + digit()?).ok()?);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

pub(crate) fn validate(
    routes: &BTreeMap<String, HttpRoute>,
    functions: &BTreeMap<String, Function>,
) -> Result<(), &'static str> {
    if routes.len() > MAX_ROUTES {
        return Err("too many HTTP routes");
    }
    let mut patterns = BTreeSet::new();
    for (name, route) in routes {
        if !ascii_identifier(name, 64) {
            return Err("invalid HTTP route name");
        }
        if functions.get(&http_function(name)).is_none_or(|function| function.kind != FunctionKind::Action) {
            return Err("HTTP route without an action");
        }
        if !route.path.starts_with('/') || route.path.len() > MAX_PATH_BYTES {
            return Err("an HTTP path must begin with / and take at most 256 bytes");
        }
        let mut names = BTreeSet::new();
        let mut pattern = Vec::new();
        for segment in segments(&route.path) {
            if let Some(name) = segment.strip_prefix(':') {
                if !ascii_identifier(name, 64) || !names.insert(name) {
                    return Err("an HTTP path names a segment twice or without an identifier");
                }
                pattern.push(None);
            } else {
                let literal = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
                if !segment.bytes().all(literal)
                    || matches!(segment, "." | "..")
                    || (segment.is_empty() && route.path != "/")
                {
                    return Err("an HTTP path's segments take only letters, digits, -, ., _ and ~");
                }
                pattern.push(Some(segment));
            }
        }
        if !patterns.insert((route.method, pattern)) {
            return Err("two HTTP routes match the same method and path");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Schema, Visibility};

    fn routes(declared: &[(&str, HttpMethod, &str)]) -> BTreeMap<String, HttpRoute> {
        let route = |(name, method, path): &(&str, HttpMethod, &str)| {
            ((*name).to_owned(), HttpRoute { method: *method, path: (*path).into() })
        };
        declared.iter().map(route).collect()
    }

    #[test]
    fn requests_take_the_most_literal_route_and_decode_its_names() {
        let routes = routes(&[
            ("any", HttpMethod::Get, "/players/:id"),
            ("me", HttpMethod::Get, "/players/me"),
            ("root", HttpMethod::Post, "/"),
        ]);
        let matched = |method, path| match_http(&routes, method, path);
        let any = |id: &str| HttpMatch::Route { name: "any", params: vec![("id", id.into())] };
        assert_eq!(matched("GET", "/players/me"), HttpMatch::Route { name: "me", params: vec![] });
        assert_eq!(matched("HEAD", "/players/a%2Fb%20c"), any("a/b c"));
        assert_eq!(matched("POST", "/"), HttpMatch::Route { name: "root", params: vec![] });
        assert_eq!(matched("POST", "/players/me"), HttpMatch::Methods([HttpMethod::Get].into()));
        for path in ["/players", "/players/", "/players/a/", "/players/a/b", "/players/%zz", "/players/%ff"] {
            assert_eq!(matched("GET", path), HttpMatch::None, "{path}");
        }
    }

    #[test]
    fn duplicate_and_malformed_routes_are_rejected() {
        let check = |declared: &[(&str, HttpMethod, &str)]| {
            let function = Function {
                kind: FunctionKind::Action,
                visibility: Visibility::Internal,
                export: String::new(),
                arguments: Schema::Null,
                result: Schema::Null,
            };
            let functions = declared.iter().map(|(name, ..)| (http_function(name), function.clone())).collect();
            validate(&routes(declared), &functions)
        };
        assert!(check(&[("a", HttpMethod::Get, "/x/:a"), ("b", HttpMethod::Post, "/x/:a")]).is_ok());
        assert!(check(&[("a", HttpMethod::Get, "/x/:a"), ("b", HttpMethod::Get, "/x/:b")]).is_err());
        for path in ["x", "/x/", "//x", "/x/:", "/:a/:a", "/a b", "/../x", "/x?y"] {
            assert!(check(&[("a", HttpMethod::Get, path)]).is_err(), "{path}");
        }
    }
}
