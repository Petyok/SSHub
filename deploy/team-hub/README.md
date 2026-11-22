# sshub team hub

A team Hub is a relay with a permanent address and a copy of the team's signed logs. Your devices keep
working without it. It holds no readable secrets (Stage 1 shares host entries only, no passwords).

The Dockerfile runs `sshub-team-authkeys --selftest` and `sshd -t` at build time against the real
`HostKey` path (the one the entrypoint creates), so a broken `sshd_config`, a wrong key path or a lint
failure fails the build.

## The one unix account

The container has ONE unix account, `hub` (uid 10001). Every team member and every invite uses it.
People are told apart by the forced command on the key line they matched (`sshub team-serve --device
<id>`), not by a unix account. Anyone who holds a key line can only run that command; sshd gives no
shell, no forwarding and no tty. Do not add other accounts, and do not add keys by hand: the keys come
from one rendered file that sshub writes.

## Operator steps

1. Start the container (port 2222 by default, `HUB_PORT` changes it):

   ```sh
   cd deploy/team-hub
   docker compose up -d --build
   ```

   The first start creates the SSH host key on the volume at
   `team-hub/ssh-host-keys/ssh_host_ed25519_key`. It never creates an `authorized_keys`.

2. Initialise the Hub and get the claim string (one time per Hub):

   ```sh
   docker compose exec -u hub team-hub sshub team-hub init --address hub.example.com:2222
   ```

   Full form: `team-hub init --address <host:port> [--restore --genesis <hex64>] [--json]`. `--address` is
   the `host:port` members will dial; it goes into the claim string. It prints a string starting
   `sshub-claim:1:` (with `--json`: the same fields, including `hub_pub` and `genesis`). Whoever holds it
   can create the team on this Hub once; treat it like a password and hand it only to the future owner.
   The first team created closes the claim door.

3. On the owner's machine: `sshub team create --claim <string>`. After that, invite people with
   `sshub team invite`; the Hub renders their keys by itself.

## Backup and restore

```sh
docker compose exec -it -u hub team-hub sshub team-hub backup --encrypt
docker compose exec -T -u hub team-hub sshub team-hub backup --encrypt --passphrase-file /run/secrets/backup-pass
docker compose exec -T -u hub team-hub sshub team-hub restore /path/in/container/hub-backup.bin
```

A backup is a `VACUUM INTO` snapshot of every domain database (consistent while the Hub runs) plus the
Hub's keys (`team-hub/device.key` and the SSH host key), and is created with mode 0600. **It holds the
Hub's private keys and may not leave the operator's control without a strong passphrase**: use
`--encrypt` whenever the file leaves this machine.

The passphrase is read only from a tty (echo off, asked twice) or, for cron, from
`--passphrase-file <path>` (a regular file, mode 0600). Never put it in an environment variable or on the
command line.

Restoring on a new Hub: run `sshub team-hub init --address <host:port> --restore --genesis <hex64>`
(`--genesis` is required; take the hash from `team export-roster` or an invite link; the restore door
refuses any roster that does not start from it), give the owner the new claim string, then
`sshub team hub-rekey --claim <string>` so members pin the new Hub. A Hub restored from an older backup
is healed by the members, who push the tails of their logs on their next round.

Where backups may NOT go:

- Not into the container image, not onto the data volume's own directory tree that is itself backed up
  unencrypted, not into any git repository, chat or ticket.
- Not unencrypted onto a shared or third-party disk or bucket. An unencrypted backup holds the Hub
  identity key and the claim hash, which lets a thief impersonate this Hub.
- Not into a place the Hub's own account can overwrite (a bind mount inside the container): a Hub
  compromise must not also destroy the backups.

## Operations

- Logs: `docker compose logs -f team-hub`. Rejected requests log one line each, without op contents.
- The host key lives on the volume. Removing the volume gives the Hub a new identity, and members will be
  told the key changed.
- Rendered keys: `team-hub/authorized_keys.rendered`. sshd reads it through `sshub-team-authkeys`, which
  prints only lines that match the four allowed templates and drops everything else. Check it with
  `docker compose exec team-hub sshub-team-authkeys --selftest`.
- e2e builds: `CARGO_FEATURES=e2e-hooks,team-test-forger docker compose up -d --build`. Never use these
  features for a real Hub.
- Environment: the image sets `SSHUB_DATA_DIR` and `SSHUB_CONFIG_DIR` for `docker compose exec`, and
  `sshd_config` repeats them with `SetEnv` so forced commands see the same profile root
  (`/home/hub/.local/share/sshub`). sshd runs as root and is the only process; forced commands run as `hub`.
- e2e hooks: `SetEnv` cannot pass `SSHUB_E2E_*` (sshd only accepts the names it is told to), so the e2e
  image sets them in its own image `ENV`, not through sshd.
