pub mod mremoteng;
pub mod putty;
pub mod termius_csv;

/// Refuse a row whose address or login is outside the host-name allowlist
/// before it is stored: an imported file is somebody else's text, and the
/// destination reaches an ssh argv and, behind a ProxyJump on OpenSSH < 9.6,
/// a shell. Counted in `skipped_invalid` by every importer.
pub(crate) fn check_destination(address: &str, username: Option<&str>) -> anyhow::Result<()> {
    match crate::ssh::destination_problem(address, username) {
        Some(problem) => Err(anyhow::anyhow!(problem)),
        None => Ok(()),
    }
}

/// Insert `rows`, or with `dry_run` only decide, skipping names already stored
/// (or earlier in the file) and rows the store refuses. Preview and import
/// share this so a preview counts what the import will do. Returns the report
/// and the rows that were (or would be) imported.
pub(crate) fn import_hosts(
    store: &crate::store::LauncherStore,
    rows: Vec<crate::store::NewHost>,
    skipped_non_ssh: usize,
    dry_run: bool,
) -> anyhow::Result<(HostImportReport, Vec<crate::store::NewHost>)> {
    let mut report = HostImportReport {
        skipped_non_ssh,
        ..Default::default()
    };
    let mut imported: Vec<crate::store::NewHost> = Vec::new();
    for row in rows {
        if imported.iter().any(|done| done.name == row.name)
            || store.get_host_by_name(&row.name)?.is_some()
        {
            report.skipped_existing += 1;
            continue;
        }
        // A refused row is skipped, not fatal: the rest of the file is still
        // worth importing, and the count says something was dropped.
        let accepted = check_destination(&row.address, row.username.as_deref()).and_then(|()| {
            if dry_run {
                crate::store::check_new_host(&row)
            } else {
                store.create_host(&row).map(|_| ())
            }
        });
        match accepted {
            Ok(()) => {
                report.imported += 1;
                imported.push(row);
            }
            Err(e) => {
                eprintln!("sshub: skipping host '{}': {e:#}", row.name);
                report.skipped_invalid += 1;
            }
        }
    }
    Ok((report, imported))
}

/// Result of a third-party host import (mRemoteNG, PuTTY). Kept lean: these
/// importers only create hosts (no identities/passwords), so unlike
/// [`termius_csv::CsvImportReport`] there are no credential counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HostImportReport {
    /// Hosts newly inserted into the launcher store.
    pub imported: usize,
    /// SSH hosts skipped because a launcher host with the same name exists.
    pub skipped_existing: usize,
    /// Entries skipped because they are not SSH connections (RDP/VNC/telnet/…).
    pub skipped_non_ssh: usize,
    /// Entries the store refused: a name, address or username starting with
    /// `-`, which ssh would read as an option rather than a host (issue #101).
    /// One poisoned row does not cost the rest of the file.
    pub skipped_invalid: usize,
}
