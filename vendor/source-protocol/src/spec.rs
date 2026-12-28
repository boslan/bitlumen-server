//! Canonical OpenAPI route manifests and zero-dependency parity verification.

pub const OPENAPI_CORE_YAML: &str = include_str!("../spec/core-openapi.yaml");
pub const OPENAPI_ASYNC_YAML: &str = include_str!("../spec/async-openapi.yaml");
pub const API_V1_PREFIX: &str = "/api/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProtocolMethod {
    Get,
    Head,
    Post,
    Delete,
}

impl ProtocolMethod {
    fn from_yaml_key(key: &str) -> Option<Self> {
        match key {
            "get" => Some(Self::Get),
            "head" => Some(Self::Head),
            "post" => Some(Self::Post),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolRoute {
    pub path: &'static str,
    pub methods: &'static [ProtocolMethod],
}

pub const CORE_V1_ROUTES: &[ProtocolRoute] = &[
    ProtocolRoute {
        path: "/api/v1/health",
        methods: &[ProtocolMethod::Get],
    },
    ProtocolRoute {
        path: "/api/v1/device/code",
        methods: &[ProtocolMethod::Post],
    },
    ProtocolRoute {
        path: "/api/v1/device/token",
        methods: &[ProtocolMethod::Post],
    },
    ProtocolRoute {
        path: "/api/v1/device/revoke",
        methods: &[ProtocolMethod::Post],
    },
    ProtocolRoute {
        path: "/api/v1/device/claim",
        methods: &[ProtocolMethod::Post],
    },
    ProtocolRoute {
        path: "/api/v1/me",
        methods: &[ProtocolMethod::Get],
    },
    ProtocolRoute {
        path: "/api/v1/resolve",
        methods: &[ProtocolMethod::Get],
    },
    ProtocolRoute {
        path: "/api/v1/library",
        methods: &[ProtocolMethod::Get],
    },
    ProtocolRoute {
        path: "/api/v1/diag/download",
        methods: &[ProtocolMethod::Get],
    },
];

pub const ASYNC_V1_ROUTES: &[ProtocolRoute] = &[
    ProtocolRoute {
        path: "/api/v1/request",
        methods: &[ProtocolMethod::Post],
    },
    ProtocolRoute {
        path: "/api/v1/progress",
        methods: &[ProtocolMethod::Get],
    },
    ProtocolRoute {
        path: "/api/v1/request/{job_id}",
        methods: &[ProtocolMethod::Delete],
    },
];

fn parse_openapi_paths(yaml: &str) -> Result<Vec<(String, Vec<ProtocolMethod>)>, String> {
    let mut in_paths = false;
    let mut out: Vec<(String, Vec<ProtocolMethod>)> = Vec::new();
    for raw in yaml.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_paths = trimmed == "paths:";
            continue;
        }
        if !in_paths {
            continue;
        }
        if indent == 2 && trimmed.starts_with('/') && trimmed.ends_with(':') {
            let rel = trimmed.trim_end_matches(':');
            out.push((format!("{API_V1_PREFIX}{rel}"), Vec::new()));
        } else if indent == 4 && trimmed.ends_with(':') {
            let key = trimmed.trim_end_matches(':');
            if let Some(method) = ProtocolMethod::from_yaml_key(key) {
                let Some((_, methods)) = out.last_mut() else {
                    return Err(format!("method {key} before path entry"));
                };
                methods.push(method);
            }
        }
    }
    if out.is_empty() {
        return Err("no paths found in OpenAPI spec".to_string());
    }
    for (_, methods) in &mut out {
        methods.sort();
        methods.dedup();
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn check_route_table(
    label: &str,
    yaml: &str,
    expected_routes: &[ProtocolRoute],
) -> Result<(), String> {
    let actual = parse_openapi_paths(yaml)?;
    let mut expected: Vec<(String, Vec<ProtocolMethod>)> = expected_routes
        .iter()
        .map(|r| {
            let mut methods = r.methods.to_vec();
            methods.sort();
            methods.dedup();
            (r.path.to_string(), methods)
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    if actual != expected {
        return Err(format!(
            "{label} route mismatch:\n  yaml:     {actual:?}\n  expected: {expected:?}"
        ));
    }
    Ok(())
}

/// Verifies that both embedded OpenAPI specs match `CORE_V1_ROUTES` and `ASYNC_V1_ROUTES` 1:1.
pub fn verify_openapi_route_parity() -> Result<(), String> {
    check_route_table("core-openapi.yaml", OPENAPI_CORE_YAML, CORE_V1_ROUTES)?;
    check_route_table("async-openapi.yaml", OPENAPI_ASYNC_YAML, ASYNC_V1_ROUTES)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_openapi_specs_match_route_constants() {
        assert_eq!(verify_openapi_route_parity(), Ok(()));
    }

    #[test]
    fn embedded_openapi_specs_stay_brand_neutral() {
        let forbidden = ["bitlumen", "torrserver"];
        for (name, content) in [
            ("core-openapi.yaml", OPENAPI_CORE_YAML),
            ("async-openapi.yaml", OPENAPI_ASYNC_YAML),
        ] {
            let lower = content.to_ascii_lowercase();
            for token in forbidden {
                assert!(
                    !lower.contains(token),
                    "{name} leaked brand token '{token}'"
                );
            }
        }
    }
}
