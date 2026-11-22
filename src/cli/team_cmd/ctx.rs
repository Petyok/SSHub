//! What every team verb needs: the profile, the credential store (opened
//! lazily, only by verbs that load a key), and the selectors for a team, a
//! space, a member and a locally held op.

use std::cell::OnceCell;

use anyhow::Result;
use sshub_sync_proto::team::{DomainId, MemberId, ShareId, TeamId};

use crate::credentials::PasswordStore;
use crate::profile::ProfilePaths;
use crate::store::LauncherStore;
use crate::sync::crypto::DeviceIdentity;
use crate::sync::domain_gate::DomainKind;
use crate::team::{domain, roster};

use super::args::Parsed;
use super::refuse;
use crate::team::words::cant;

pub struct Ctx {
    pub paths: ProfilePaths,
    secrets: OnceCell<Box<dyn PasswordStore>>,
}

impl Ctx {
    pub fn new(paths: ProfilePaths) -> Self {
        Self {
            paths,
            secrets: OnceCell::new(),
        }
    }

    /// The credential store; opening it may prompt on a locked keyring, so only
    /// verbs that load a device key call it.
    pub fn secrets(&self) -> &dyn PasswordStore {
        self.secrets
            .get_or_init(|| crate::credentials::open_for_profile(&self.paths))
            .as_ref()
    }

    pub fn now(&self) -> i64 {
        crate::store::now_ts()
    }

    /// Every team on this profile with its name.
    pub fn teams(&self) -> Result<Vec<(TeamId, String)>> {
        let mut out = Vec::new();
        for team in domain::teams(&self.paths)? {
            let roster = self.roster(&team)?;
            // A directory whose join never finished has no policy yet: it is named by its id.
            let name = roster::policy(&roster).map_or_else(|_| team.hex(), |p| p.name);
            out.push((team, name));
        }
        Ok(out)
    }

    /// Does this member list hold a created team (a join that was cut short leaves
    /// a directory without one)?
    pub fn joined(&self, roster: &LauncherStore) -> bool {
        roster::policy(roster).is_ok()
    }

    /// The refusal for a team directory a join never finished.
    pub fn not_joined(&self, team: &TeamId, action: &str) -> anyhow::Error {
        refuse(cant(
            action,
            "this team was not joined completely",
            &[&format!(
                "Run sshub team forget {} and join again with a new invite.",
                team.hex()
            )],
        ))
    }

    /// A team by hex16 id or by name. `None` when nothing matches; a name held
    /// by two teams is refused.
    pub fn team_by(&self, sel: &str, action: &str) -> Result<Option<TeamId>> {
        let teams = self.teams()?;
        if let Ok(id) = TeamId::parse(sel) {
            return Ok(teams.iter().find(|(t, _)| *t == id).map(|(t, _)| *t));
        }
        let named: Vec<_> = teams.iter().filter(|(_, n)| n == sel).collect();
        match named.as_slice() {
            [] => Ok(None),
            [(t, _)] => Ok(Some(*t)),
            _ => Err(refuse(cant(
                action,
                &format!("more than one team is called {sel}"),
                &["Use the team id (sshub team list)."],
            ))),
        }
    }

    /// The team a verb acts on: `--team` (id or name), else the only team on
    /// this profile.
    pub fn team(&self, p: &Parsed, action: &str) -> Result<TeamId> {
        if let Some(sel) = p.value("team") {
            return self.team_by(sel, action)?.ok_or_else(|| {
                refuse(cant(
                    action,
                    &format!("there is no team {sel} on this profile"),
                    &["Run sshub team list."],
                ))
            });
        }
        let teams = self.teams()?;
        match teams.as_slice() {
            [] => Err(refuse(cant(
                action,
                "this profile has no team yet",
                &["Join one with sshub team join <link>, or make one with sshub team create."],
            ))),
            [(t, _)] => Ok(*t),
            _ => Err(refuse(cant(
                action,
                "this profile has more than one team",
                &["Add --team <name>."],
            ))),
        }
    }

    /// The member list of a team (the roster database).
    pub fn roster(&self, team: &TeamId) -> Result<LauncherStore> {
        domain::open(&self.paths, team, team, DomainKind::Roster)
    }

    /// This device's key for `team`.
    pub fn identity(&self, team: &TeamId) -> Result<DeviceIdentity> {
        domain::identity(&self.paths, self.secrets(), team)
    }

    /// A member by name (exact) or hex16 id.
    pub fn member(&self, roster: &LauncherStore, sel: &str, action: &str) -> Result<MemberId> {
        let rows = roster::members(roster)?;
        if let Ok(id) = MemberId::parse(sel) {
            if rows.iter().any(|r| r.member == id) {
                return Ok(id);
            }
        }
        let mut ids: Vec<MemberId> = rows
            .iter()
            .filter(|r| r.member_name == sel)
            .map(|r| r.member)
            .collect();
        ids.sort();
        ids.dedup();
        match ids.as_slice() {
            [id] => Ok(*id),
            [] => Err(refuse(cant(
                action,
                &format!("there is no member called {sel}"),
                &["Run sshub team members."],
            ))),
            _ => Err(refuse(cant(
                action,
                &format!("more than one member is called {sel}"),
                &["Use the member id (sshub team members --json)."],
            ))),
        }
    }

    /// A space by name or hex16 id.
    pub fn space(
        &self,
        team: &TeamId,
        roster: &LauncherStore,
        sel: &str,
        action: &str,
    ) -> Result<ShareId> {
        let rows = crate::team::view::visible_spaces(
            &self.paths,
            team,
            roster,
            &self.identity(team)?.public().device_id(),
        )?;
        if let Ok(id) = DomainId::parse(sel) {
            if rows.iter().any(|r| r.share == id) {
                return Ok(id);
            }
        }
        let named: Vec<_> = rows.iter().filter(|r| r.name == sel).collect();
        match named.as_slice() {
            [r] => Ok(r.share),
            [] => Err(refuse(cant(
                action,
                &format!("there is no space \"{sel}\""),
                &["Run sshub team list."],
            ))),
            _ => Err(refuse(cant(
                action,
                &format!("more than one space is called \"{sel}\""),
                &["Use the space id (sshub team list --json)."],
            ))),
        }
    }
}
