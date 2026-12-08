use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use candid::CandidType;
use http::Uri;
use ic_auth_types::{ByteBufB64, cbor_into_vec};
use ic_http_certification::{HeaderField, HttpRequest};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

use crate::store;

#[derive(CandidType, Deserialize, Serialize, Clone, Default)]
pub struct HttpResponse {
    pub status_code: u16,
    pub headers: Vec<HeaderField>,
    pub body: ByteBufB64,
    pub upgrade: Option<bool>,
}

static CBOR: &str = "application/cbor";
static JSON: &str = "application/json";
static IC_CERTIFICATE_HEADER: &str = "ic-certificate";
static IC_CERTIFICATE_EXPRESSION_HEADER: &str = "ic-certificateexpression";
static CERTIFIED_EXPR_PATH: LazyLock<String> = LazyLock::new(|| {
    BASE64.encode(
        cbor_into_vec(&store::state::DEFAULT_EXPR_PATH.to_expr_path())
            .expect("failed to serialize expr path"),
    )
});

#[ic_cdk::query(hidden = true)]
fn http_request(request: HttpRequest<'static>) -> HttpResponse {
    if let Some(response) = crate::http_config::response(&request) {
        return response;
    }
    let certified_data = ic_cdk::api::data_certificate().expect("no data certificate available");

    let req_uri = match parse_uri(request.url()) {
        Ok(url) => url,
        Err(err) => {
            return HttpResponse {
                status_code: 400,
                headers: vec![
                    ("x-content-type-options".to_string(), "nosniff".to_string()),
                    ("content-type".to_string(), "text/plain".to_string()),
                ],
                body: err.into_bytes().into(),
                upgrade: None,
            };
        }
    };

    let witness = match store::state::http_tree_with(|t| {
        t.witness(&store::state::DEFAULT_CERT_ENTRY, request.url())
    }) {
        Ok(witness) => witness,
        Err(err) => {
            return HttpResponse {
                status_code: 400,
                headers: vec![
                    ("x-content-type-options".to_string(), "nosniff".to_string()),
                    ("content-type".to_string(), "text/plain".to_string()),
                ],
                body: format!("invalid request url: {err:?}").into_bytes().into(),
                upgrade: None,
            };
        }
    };

    let mut headers = vec![
        ("x-content-type-options".to_string(), "nosniff".to_string()),
        (
            IC_CERTIFICATE_EXPRESSION_HEADER.to_string(),
            store::state::DEFAULT_CEL_EXPR.clone(),
        ),
        (
            IC_CERTIFICATE_HEADER.to_string(),
            format!(
                "certificate=:{}:, tree=:{}:, expr_path=:{}:, version=2",
                BASE64.encode(certified_data),
                BASE64.encode(cbor_into_vec(&witness).expect("failed to serialize witness")),
                CERTIFIED_EXPR_PATH.as_str(),
            ),
        ),
    ];

    let in_cbor = supports_cbor(request.headers());

    let rt = match (request.method().as_str(), req_uri.path()) {
        ("GET" | "HEAD", "/") => {
            let info = store::state::info();
            if in_cbor {
                cbor_into_vec(&info)
                    .map_err(|err| format!("failed to serialize info to cbor: {err}"))
            } else {
                serde_json::to_vec(&info)
                    .map_err(|err| format!("failed to serialize info to json: {err}"))
            }
        }
        (method, path) => Err(format!("http_request, method {method}, path: {path}")),
    };

    match rt {
        Ok(body) => {
            if in_cbor {
                headers.push(("content-type".to_string(), CBOR.to_string()));
            } else {
                headers.push(("content-type".to_string(), JSON.to_string()));
            }
            headers.push(("content-length".to_string(), body.len().to_string()));
            HttpResponse {
                status_code: 200,
                headers,
                body: if request.method().as_str() == "HEAD" {
                    Vec::new().into()
                } else {
                    body.into()
                },
                upgrade: None,
            }
        }
        Err(err) => {
            headers.push(("content-type".to_string(), "text/plain".to_string()));
            HttpResponse {
                status_code: if matches!(request.method().as_str(), "GET" | "HEAD") {
                    404
                } else {
                    405
                },
                headers,
                body: if request.method().as_str() == "HEAD" {
                    Vec::new().into()
                } else {
                    err.into_bytes().into()
                },
                upgrade: None,
            }
        }
    }
}

fn parse_uri(s: &str) -> Result<Uri, String> {
    let uri = s
        .parse::<Uri>()
        .map_err(|err| format!("failed to parse url {s}, error: {err}"))?;
    if s.starts_with('/') || (uri.scheme().is_some() && uri.authority().is_some()) {
        Ok(uri)
    } else {
        Err(format!(
            "url must be an absolute URI or start with '/': {s}"
        ))
    }
}

fn supports_cbor(headers: &[HeaderField]) -> bool {
    let accepts: Vec<_> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("accept"))
        .collect();
    if accepts.is_empty() {
        return headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-type")
                && value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case(CBOR)
        });
    }
    let mut cbor = None;
    let mut json = None;
    let mut wildcard = 0.0f32;
    for (_, value) in accepts {
        for item in value.split(',') {
            let mut parts = item.split(';');
            let mime = parts.next().unwrap_or_default().trim();
            let quality = parts
                .find_map(|p| {
                    let (key, value) = p.trim().split_once('=')?;
                    key.eq_ignore_ascii_case("q")
                        .then(|| value.trim().parse::<f32>().unwrap_or(0.0))
                })
                .unwrap_or(1.0);
            let quality = if (0.0..=1.0).contains(&quality) {
                quality
            } else {
                0.0
            };
            if mime.eq_ignore_ascii_case(CBOR) {
                cbor = Some(quality);
            } else if mime.eq_ignore_ascii_case(JSON) {
                json = Some(quality);
            } else if mime == "*/*" || mime.eq_ignore_ascii_case("application/*") {
                wildcard = quality;
            }
        }
    }
    cbor.is_some_and(|q| q > 0.0 && q >= json.unwrap_or(wildcard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_cbor_matches_header_names_and_values_case_insensitively() {
        assert!(supports_cbor(&[(
            "Accept".to_string(),
            "Application/CBOR".to_string()
        )]));
        assert!(supports_cbor(&[(
            "CONTENT-TYPE".to_string(),
            "application/cbor; charset=binary".to_string()
        )]));
        assert!(!supports_cbor(&[(
            "accept".to_string(),
            "application/json".to_string()
        )]));
    }

    #[test]
    fn explicit_zero_quality_disallows_cbor() {
        assert!(!supports_cbor(&[(
            "Accept".into(),
            "application/cbor;q=0, */*;q=1".into()
        )]));
        assert!(!supports_cbor(&[(
            "Accept".into(),
            "application/cbor;q=0.1, application/json;q=0.9".into()
        )]));
        assert!(supports_cbor(&[(
            "Accept".into(),
            "application/cbor;q=1, application/json;q=0.9".into()
        )]));
    }

    #[test]
    fn parses_gateway_and_absolute_request_uris() {
        assert_eq!(parse_uri("/?id=1").unwrap().path(), "/");
        assert_eq!(
            parse_uri("https://bridge.example/info?id=1")
                .unwrap()
                .path(),
            "/info"
        );
        assert!(parse_uri("not-an-origin-form-uri").is_err());
    }
}
