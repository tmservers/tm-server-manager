/// Optional so the manager can run without looking up players.
#[spacetimedb::env]
pub struct Env {
    pub NADEO_CLIENT_ID: Option<String>,
    pub NADEO_CLIENT_SECRET: Option<String>,
    pub NADEO_SERVICE_LOGIN: Option<String>,
    pub NADEO_SERVICE_PASSWORD: Option<String>,
}
