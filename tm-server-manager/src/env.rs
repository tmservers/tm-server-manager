/// Optional so the manager can run without Trackmania name resolution or the ghost archive.
#[spacetimedb::env]
pub struct Env {
    pub NADEO_CLIENT_ID: Option<String>,
    pub NADEO_CLIENT_SECRET: Option<String>,
    /// Like `https://<account>.r2.cloudflarestorage.com`.
    pub S3_ENDPOINT: Option<String>,
    pub S3_BUCKET: Option<String>,
    /// `auto` unless set, which is the region of Cloudflare R2.
    pub S3_REGION: Option<String>,
    pub S3_ACCESS_KEY: Option<String>,
    pub S3_SECRET_KEY: Option<String>,
}
