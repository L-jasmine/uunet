//! Verified account rights for controller connections. Protocol and public key:
//! OpenUUYC main (7922e25c), account/api/entitlements.rs and protocol/entitlements.rs.
use super::{BASE_URL, Envelope, NrdClient, Scope};
use anyhow::{Context, Result, ensure};
use base64::Engine;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const PATH: &str = "/api/v1/member/entitlements";
const PUBLIC_KEY: &str = "MIIBCgKCAQEAxFwOA5SFhnnn3AbEa9IJt3dd7wuyMj3vuowmxM6xHogzjFY96OuwUmyGaBKd91nZla5/lbUZ/6rnsOQGo3TqBbiA4arexZULy129zwvTsA0jz6m6h/xjIxho3YkmAHKcK+AuGXPsy3r9fIqAqRx/VGB5vRtnJ0Hz/K1BZIUJgQAm0zhwqjPPTpQSgi7kWm61sNXwIrsYwetf1sZm0KEevUeBYZvkHCdFvTb0NqsS45VR+XaczUScssMdwkRJSIV8MAjdvx0ldM8u15HdynNUN7zFMuR7buqigCdJAhuVp+ZUFcXT34W05neUR8M4743qVU2Gn7HgpvTvQlyTzDYCGwIDAQAB";

#[derive(Deserialize)]
struct Table {
    user_id: String,
    platform: i32,
    expired_at: u64,
    features: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct Period {
    start_time: Option<u64>,
    end_time: Option<u64>,
    grant_type: u32,
    limit: serde_json::Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct Feature {
    periods: Vec<Period>,
}

impl Feature {
    fn valid(&self) -> bool {
        (1..=128).contains(&self.periods.len())
            && self.periods.iter().all(|p| {
                p.grant_type <= 2 && p.start_time.zip(p.end_time).is_none_or(|(a, b)| a < b)
            })
    }

    fn enabled(&self, now: u64) -> Option<bool> {
        // Period order is authoritative, even when intervals overlap.
        self.periods
            .iter()
            .find(|p| p.start_time.is_none_or(|a| now >= a) && p.end_time.is_none_or(|b| now < b))?
            .limit
            .get("enable")?
            .as_bool()
    }
}

pub(crate) struct VerifiedRights {
    features: BTreeMap<String, Feature>,
    received: Instant,
    timestamp: u64,
    expires: u64,
}

impl VerifiedRights {
    fn now(&self) -> u64 {
        self.timestamp
            .saturating_add(self.received.elapsed().as_secs())
    }

    pub(crate) fn refresh_after(&self) -> Duration {
        // Refresh before expiry, without busy-looping on short-lived tables.
        Duration::from_secs(
            self.expires
                .saturating_sub(self.now())
                .saturating_sub(30)
                .clamp(10, 300),
        )
    }

    /// Select only rates and auto-quality tiers covered by the current signed periods.
    pub(crate) fn capture_limits(&self) -> Option<(i32, i32)> {
        let now = self.now();
        if now >= self.expires {
            return None;
        }
        let limit = |name: &str, field: &str| {
            self.features
                .get(name)?
                .periods
                .iter()
                .find(|p| {
                    p.start_time.is_none_or(|a| now >= a) && p.end_time.is_none_or(|b| now < b)
                })?
                .limit
                .get(field)
        };
        let fps = limit("screen_refresh_rate", "fps")?;
        let quality = limit("screen_quality", "quality")?;
        let rate = [144, 90, 60, 30].into_iter().find(|&n| match fps {
            Value::Null => true,
            Value::Array(a) => a.contains(&Value::from(n)),
            Value::Number(max) => max.as_i64().is_some_and(|m| m >= i64::from(n)),
            _ => false,
        })?;
        let (tier, _) = [(4, "bluray"), (3, "hd"), (2, "general")]
            .into_iter()
            .find(|(_, q)| {
                quality.is_null()
                    || quality
                        .as_array()
                        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(*q)))
            })?;
        Some((rate, tier))
    }

    pub(crate) fn enabled(&self, name: &str) -> Option<bool> {
        let now = self.now();
        if now >= self.expires {
            return None;
        }
        self.features.get(name)?.enabled(now)
    }

    pub(crate) fn wire(&self) -> Result<(String, u64)> {
        let now = self.now();
        ensure!(now < self.expires, "连接前权益表已过期");
        #[derive(Serialize)]
        struct Schedule<'a> {
            features: &'a BTreeMap<String, Feature>,
        }
        let data = serde_json::to_string(&Schedule {
            features: &self.features,
        })?;
        ensure!(data.len() <= 1024 * 1024, "权益快照过大");
        Ok((data, now))
    }
}

fn verify(headers: &HeaderMap, body: &[u8], nonce: &str) -> Result<u64> {
    let mut fields = BTreeMap::new();
    for (name, value) in headers {
        if name.as_str().starts_with("x-param-") {
            ensure!(
                fields.insert(name.as_str(), value.to_str()?).is_none(),
                "权益响应签名头重复"
            );
        }
    }
    ensure!(
        fields.get("x-param-nonce").copied() == Some(nonce),
        "权益响应 nonce 不匹配"
    );
    let hex = fields.remove("x-param-sign").context("权益响应无签名")?;
    ensure!(
        hex.len() == 512 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "权益响应签名格式无效"
    );
    let signature = (0..512)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()?;
    let mut signed = fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
        .into_bytes();
    signed.extend_from_slice(body);
    let key = base64::engine::general_purpose::STANDARD.decode(PUBLIC_KEY)?;
    ring::signature::UnparsedPublicKey::new(
        &ring::signature::RSA_PKCS1_2048_8192_SHA1_FOR_LEGACY_USE_ONLY,
        key,
    )
    .verify(&signed, &signature)
    .map_err(|_| anyhow::anyhow!("权益响应验签失败"))?;
    fields
        .get("x-param-ts")
        .and_then(|ts| ts.parse().ok())
        .filter(|ts| *ts > 0)
        .context("权益服务器时间无效")
}

impl NrdClient {
    pub(crate) async fn query_rights(&self) -> Result<VerifiedRights> {
        let user = self.user_id.as_deref().context("权益查询需要登录")?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let headers = self.signed_headers("GET", PATH, &[], Scope::AccountDevice, Some(&nonce));
        let mut response = self
            .http
            .get(format!("{BASE_URL}{PATH}"))
            .headers(headers)
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(body.len() + chunk.len() <= 2 * 1024 * 1024, "权益响应过大");
            body.extend_from_slice(&chunk);
        }
        let timestamp = verify(response.headers(), &body, &nonce)?;
        let envelope: Envelope<Value> = serde_json::from_slice(&body)?;
        ensure!(envelope.code == 0, "权益查询失败: {}", envelope.code);
        let table: Table = serde_json::from_value(envelope.data.context("权益表为空")?)?;
        ensure!(
            table.user_id == user && table.platform == 1,
            "权益账号或平台不匹配"
        );
        ensure!(timestamp < table.expired_at, "权益表已过期");
        ensure!(
            (1..=512).contains(&table.features.len()),
            "权益功能数量无效"
        );
        let features: BTreeMap<_, _> = table
            .features
            .into_iter()
            .filter_map(|(name, raw)| {
                serde_json::from_value::<Feature>(raw)
                    .ok()
                    .filter(Feature::valid)
                    .map(|f| (name, f))
            })
            .collect();
        ensure!(!features.is_empty(), "没有可识别的权益");
        Ok(VerifiedRights {
            features,
            timestamp,
            expires: table.expired_at,
            received: Instant::now(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_limits_follow_current_period_and_expiry() {
        let mut rights=VerifiedRights{received:Instant::now(),timestamp:100,expires:200,
            features:serde_json::from_value(serde_json::json!({
                "screen_refresh_rate":{"periods":[{"grant_type":1,"end_time":100,"limit":{"fps":[144]}},{"grant_type":0,"limit":{"fps":[30,60]}}]},
                "screen_quality":{"periods":[{"grant_type":0,"limit":{"quality":["general","hd"]}}]}
            })).unwrap()};
        assert_eq!(rights.capture_limits(), Some((60, 3)));
        rights.expires = 100;
        assert_eq!(rights.capture_limits(), None);
    }

    #[test]
    fn mapping_attachment_only_sends_current_verified_schedule() {
        use crate::pb::build_port_mapping_connect_frames;
        use prost::Message;
        #[derive(PartialEq, Message)]
        struct Options {
            #[prost(string, tag = "9")]
            controller: String,
            #[prost(string, tag = "13")]
            schedule: String,
            #[prost(uint64, tag = "14")]
            now: u64,
        }
        let feature = serde_json::json!({"periods":[{"start_time":null,"end_time":null,"grant_type":0,"limit":{"enable":false}}]});
        let mut rights = VerifiedRights {
            features: BTreeMap::from([(
                "relay_connection".into(),
                serde_json::from_value(feature.clone()).unwrap(),
            )]),
            received: Instant::now(),
            timestamp: 100,
            expires: 200,
        };
        let id = "abcd0123456789ef";
        let frame = build_port_mapping_connect_frames(id, 2, Some(&rights)).unwrap();
        let decoded = Options::decode(frame.attachment.as_slice()).unwrap();
        assert_eq!(decoded.controller, id);
        assert!((100..200).contains(&decoded.now));
        let schedule: Value = serde_json::from_str(&decoded.schedule).unwrap();
        assert_eq!(
            schedule,
            serde_json::json!({"features":{"relay_connection":feature}})
        );
        let plain = build_port_mapping_connect_frames(id, 2, None).unwrap();
        let plain = Options::decode(plain.attachment.as_slice()).unwrap();
        assert!(plain.schedule.is_empty());
        assert_eq!(plain.now, 0);
        rights.expires = 100;
        assert!(rights.enabled("relay_connection").is_none());
        assert!(build_port_mapping_connect_frames(id, 2, Some(&rights)).is_err());
    }

    #[test]
    fn ordered_half_open_periods() {
        let feature: Feature = serde_json::from_value(serde_json::json!({"periods":[
            {"grant_type":1,"start_time":10,"end_time":20,"limit":{"enable":true}},
            {"grant_type":0,"start_time":15,"limit":{"enable":false}}
        ]}))
        .unwrap();
        assert!(feature.valid());
        assert_eq!(feature.enabled(9), None);
        assert_eq!(feature.enabled(10), Some(true));
        assert_eq!(feature.enabled(19), Some(true));
        assert_eq!(feature.enabled(20), Some(false));
    }
    #[test]
    fn rejects_wrong_nonce_duplicate_headers_and_invalid_signature() {
        let mut headers = HeaderMap::new();
        headers.insert("x-param-nonce", "abc".parse().unwrap());
        headers.insert("x-param-ts", "10".parse().unwrap());
        headers.insert("x-param-sign", "0".repeat(512).parse().unwrap());
        assert!(
            verify(&headers, b"{}", "other")
                .unwrap_err()
                .to_string()
                .contains("nonce")
        );
        assert!(
            verify(&headers, b"{}", "abc")
                .unwrap_err()
                .to_string()
                .contains("验签")
        );
        headers.append("x-param-ts", "11".parse().unwrap());
        assert!(
            verify(&headers, b"{}", "abc")
                .unwrap_err()
                .to_string()
                .contains("重复")
        );
    }
}
