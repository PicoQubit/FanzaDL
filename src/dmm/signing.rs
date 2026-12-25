use anyhow::{Result, bail};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const DMM_API_AUTH_KEY: &str = "Ft8d3S8ElF6FG8QS";

pub const X_USER_AGENT: &str = "OCULUSQUEST2_DMMVRPLAY (164, 9.0.0) API Level:34 PORTALAPP Android";

#[derive(Debug, Clone, Copy)]
pub struct AuthCodeFields<'a> {
    pub x_authorization: &'a str,

    pub x_exploit_id: &'a str,

    pub x_user_agent: &'a str,

    pub mylibrary_id: &'a str,

    pub part: &'a str,

    pub quality_group: Option<&'a str>,

    pub quality: Option<&'a str>,
}

pub fn auth_code_field_order(endpoint: &str) -> Option<&'static [&'static str]> {
    let trimmed = endpoint.trim_end_matches('/');
    let base = trimmed.strip_suffix("/dooga").unwrap_or(trimmed);
    match base {
        "/playableprovider/stream/vr" => Some(&[
            "x-authorization",
            "mylibrary_id",
            "x-exploit-id",
            "x-user-agent",
            "quality_group",
            "part",
        ]),
        "/playableprovider/download/vr" => Some(&[
            "x-user-agent",
            "quality",
            "x-authorization",
            "part",
            "mylibrary_id",
            "x-exploit-id",
        ]),
        "/playableprovider/stream/2d" => Some(&[
            "x-user-agent",
            "part",
            "x-authorization",
            "x-exploit-id",
            "mylibrary_id",
        ]),
        "/playableprovider/monthly/stream/vr" => Some(&[
            "part",
            "x-authorization",
            "x-exploit-id",
            "quality_group",
            "mylibrary_id",
            "x-user-agent",
        ]),
        "/playableprovider/monthly/download/vr" => Some(&[
            "quality",
            "x-exploit-id",
            "mylibrary_id",
            "part",
            "x-authorization",
            "x-user-agent",
        ]),
        _ => None,
    }
}

pub fn generate_api_auth_code(endpoint: &str, fields: &AuthCodeFields<'_>) -> Result<String> {
    let order = auth_code_field_order(endpoint)
        .ok_or_else(|| anyhow::anyhow!("Unsupported endpoint for x-api-auth-code: {endpoint}"))?;

    let mut mac =
        HmacSha256::new_from_slice(DMM_API_AUTH_KEY.as_bytes()).expect("HMAC accepts any key size");

    for &field in order {
        let value = match field {
            "x-authorization" => fields.x_authorization,
            "x-exploit-id" => fields.x_exploit_id,
            "x-user-agent" => fields.x_user_agent,
            "mylibrary_id" => fields.mylibrary_id,
            "part" => fields.part,
            "quality_group" => fields.quality_group.ok_or_else(|| {
                anyhow::anyhow!("Missing required field 'quality_group' for {endpoint}")
            })?,
            "quality" => fields.quality.ok_or_else(|| {
                anyhow::anyhow!("Missing required field 'quality' for {endpoint}")
            })?,
            unknown => bail!("Unknown signing field '{unknown}' for {endpoint}"),
        };
        mac.update(value.as_bytes());
    }

    Ok(hex::encode(mac.finalize().into_bytes()))
}
