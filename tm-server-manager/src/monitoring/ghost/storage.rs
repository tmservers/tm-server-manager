//! Uploads to an S3 compatible bucket, signed with AWS Signature Version 4.
use crate::{env::EnvAccess, nadeo::Failure};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use spacetimedb::{
    ProcedureContext, ReducerContext, Timestamp,
    http::{Body, Request},
};

#[derive(Clone)]
pub(super) struct Bucket {
    /// Scheme and host, without a trailing slash.
    endpoint: String,
    name: String,
    region: String,
    access_key: String,
    secret_key: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// `20130524T000000Z`
fn amz_date(at: Timestamp) -> String {
    let text = at.to_rfc3339().expect("the clock is within chrono's range");
    let mut date: String = text[..19].replace(['-', ':'], "");
    date.push('Z');
    date
}

impl Bucket {
    /// None until every value is set, which keeps the archive off.
    pub(super) fn configured(ctx: &ReducerContext) -> Option<Self> {
        let set = |value: Option<String>| value.filter(|v| !v.is_empty());
        let name = set(ctx.env.S3_BUCKET())?;
        let endpoint = set(ctx.env.S3_ENDPOINT())?;
        let endpoint = endpoint.trim_end_matches('/');
        Some(Self {
            // Cloudflare shows the address with the bucket at the end.
            endpoint: endpoint
                .strip_suffix(&format!("/{name}"))
                .unwrap_or(endpoint)
                .into(),
            name,
            region: set(ctx.env.S3_REGION()).unwrap_or_else(|| "auto".into()),
            access_key: set(ctx.env.S3_ACCESS_KEY())?,
            secret_key: set(ctx.env.S3_SECRET_KEY())?,
        })
    }

    /// The Authorization header. `headers` are sorted by their lowercase names and `path` is already encoded.
    fn authorization(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        payload: &str,
        date: &str,
    ) -> String {
        let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let signed: Vec<_> = headers.iter().map(|(k, _)| *k).collect();
        let signed = signed.join(";");
        let request = format!("{method}\n{path}\n\n{canonical_headers}\n{signed}\n{payload}");
        let day = &date[..8];
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
            hex(&Sha256::digest(request))
        );
        let key = [day, &self.region, "s3", "aws4_request"].into_iter().fold(
            format!("AWS4{}", self.secret_key).into_bytes(),
            |key, part| hmac(&key, part),
        );
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={signed},Signature={}",
            self.access_key,
            hex(&hmac(&key, &to_sign))
        )
    }

    /// Creates or overwrites the object. `key` may only hold characters that need no encoding.
    pub(super) fn put(
        &self,
        ctx: &mut ProcedureContext,
        now: Timestamp,
        key: &str,
        disposition: &str,
        bytes: Vec<u8>,
    ) -> Result<(), Failure> {
        let host = self
            .endpoint
            .strip_prefix("https://")
            .ok_or_else(|| Failure::Other("The ghost storage needs an https endpoint".into()))?;
        let path = format!("/{}/{key}", self.name);
        let date = amz_date(now);
        let payload = hex(&Sha256::digest(&bytes));
        let headers = [
            ("content-disposition", disposition),
            ("content-type", "application/octet-stream"),
            ("host", host),
            ("x-amz-content-sha256", &payload),
            ("x-amz-date", &date),
        ];
        let authorization = self.authorization("PUT", &path, &headers, &payload, &date);
        let mut request = Request::builder()
            .method("PUT")
            .uri(format!("{}{path}", self.endpoint))
            .header("authorization", authorization);
        for (name, value) in headers.into_iter().filter(|(name, _)| *name != "host") {
            request = request.header(name, value);
        }
        let request = request
            .body(Body::from_bytes(bytes))
            .map_err(|_| Failure::Other("Invalid ghost storage request".into()))?;
        let response = ctx
            .http
            .send(request)
            .map_err(|e| Failure::Other(e.to_string()))?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            code => {
                // Like `<Code>SignatureDoesNotMatch</Code>`, the rest of the body is not needed.
                let body = response.into_body().into_string_lossy();
                let reason = body
                    .split_once("<Code>")
                    .and_then(|(_, rest)| rest.split_once("</Code>"))
                    .map_or("", |(reason, _)| reason);
                Err(Failure::Other(format!("HTTP {code} {reason}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Example: PUT Object" of the Signature Version 4 documentation of S3.
    #[test]
    fn signs_like_the_example_of_the_s3_documentation() {
        let bucket = Bucket {
            endpoint: "https://examplebucket.s3.amazonaws.com".into(),
            name: "examplebucket".into(),
            region: "us-east-1".into(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        };
        let at = Timestamp::from_micros_since_unix_epoch(1_369_353_600_000_000);
        let date = amz_date(at);
        assert_eq!(date, "20130524T000000Z");
        let payload = hex(&Sha256::digest("Welcome to Amazon S3."));
        let authorization = bucket.authorization(
            "PUT",
            "/test%24file.text",
            &[
                ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                ("host", "examplebucket.s3.amazonaws.com"),
                ("x-amz-content-sha256", &payload),
                ("x-amz-date", &date),
                ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ],
            &payload,
            &date,
        );
        assert!(
            authorization.ends_with(
                "Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
            ),
            "{authorization}"
        );
    }
}
