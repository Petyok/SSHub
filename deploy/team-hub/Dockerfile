# Team Hub image: sshd plus the sshub binary. Build from the repository root (docker-compose.yml here
# does that). No secrets are baked in.
#   --build-arg CARGO_PROFILE=release        (default; `dev` builds target/debug)
#   --build-arg CARGO_FEATURES=              (default empty; e2e uses e2e-hooks,team-test-forger)

FROM rust:1-bookworm AS builder
ARG CARGO_PROFILE=release
ARG CARGO_FEATURES=
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config libssl-dev libdbus-1-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# --no-default-features: links system OpenSSL/libdbus (see Cargo.toml [features]).
RUN cargo build --profile "$CARGO_PROFILE" --locked --no-default-features \
      ${CARGO_FEATURES:+--features "$CARGO_FEATURES"} --bin sshub \
 && dir="$CARGO_PROFILE"; [ "$dir" = dev ] && dir=debug; \
    install -m 0755 "target/$dir/sshub" /out-sshub

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-server ca-certificates libssl3 libdbus-1-3 \
 && rm -rf /var/lib/apt/lists/*

COPY --from=builder /out-sshub /usr/local/bin/sshub
COPY deploy/team-hub/sshd_config /etc/ssh/sshd_config
COPY deploy/team-hub/entrypoint.sh /usr/local/bin/hub-entrypoint.sh
# AuthorizedKeysCommand must be root-owned and not writable by others, as must its directory.
COPY --chown=root:root deploy/team-hub/authkeys.sh /usr/local/bin/sshub-team-authkeys

# The one unix account. Every team member reaches it with their own key; the key line's forced command
# says who they are (see README).
# `usermod -p '*'` leaves the password unusable but not locked: sshd (UsePAM off) refuses an account
# whose shadow password field starts with `!` even for key logins. `passwd -S` prints L for `*` too, so
# the build asserts on the shadow field itself.
RUN useradd --create-home --uid 10001 --shell /bin/bash hub \
 && usermod -p '*' hub \
 && getent shadow hub | cut -d: -f2 | grep -qv '^!' \
 && install -d -o hub -g hub -m 0700 /home/hub/.local/share/sshub \
 && mkdir -p /run/sshd \
 && chmod 0755 /usr/local/bin/hub-entrypoint.sh /usr/local/bin/sshub-team-authkeys \
 && sshub-team-authkeys --selftest \
 && k=/home/hub/.local/share/sshub/team-hub/ssh-host-keys \
 && mkdir -p "$k" && ssh-keygen -q -t ed25519 -N '' -f "$k/ssh_host_ed25519_key" \
 && sshd -t -f /etc/ssh/sshd_config \
 && rm -rf /home/hub/.local/share/sshub/team-hub

ENV SSHUB_CONFIG_DIR=/home/hub/.config/sshub \
    SSHUB_DATA_DIR=/home/hub/.local/share/sshub

# sshd starts as root (it needs that to log users in) and drops to the account.
EXPOSE 2222
ENTRYPOINT ["/usr/local/bin/hub-entrypoint.sh"]
