/// Optional so the manager can run without Trackmania name resolution.
#[spacetimedb::env]
pub struct Env {
    pub NADEO_CLIENT_ID: Option<String>,
    pub NADEO_CLIENT_SECRET: Option<String>,
}
