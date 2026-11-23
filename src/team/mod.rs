//! Team Hub (SSHub #81): shared spaces on a team server. Stage 1 plan 3.1 lists who writes which
//! module; every lane replaces its own files and never edits another lane's.

pub mod agent;
pub mod authkeys;
pub mod authority;
pub mod bootstrap;
pub mod client;
pub mod connect;
pub mod domain;
pub mod effects;
#[cfg(feature = "team-test-forger")]
pub mod forger;
pub mod goodbye;
pub mod hub;
pub mod ids;
pub mod invite;
pub mod join;
pub mod migrate_team;
pub mod owner;
pub mod presets;
pub mod projection;
pub mod publish;
pub mod quota;
pub mod recovery;
pub mod relay;
pub mod review;
pub mod roster;
pub mod seen;
pub mod status;
pub mod view;
pub mod words;

#[cfg(test)]
mod tests;

/// The team op format this build speaks: [`sshub_sync_proto::team::TEAM_FORMAT`], or the value of
/// `SSHUB_E2E_TEAM_FORMAT` in a build with `--features e2e-hooks` (never in a release build).
pub fn team_format() -> u16 {
    #[cfg(feature = "e2e-hooks")]
    if let Some(n) = std::env::var("SSHUB_E2E_TEAM_FORMAT")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return n;
    }
    sshub_sync_proto::team::TEAM_FORMAT
}
