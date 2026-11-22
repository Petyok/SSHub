//! Preset defaults at `team create`: `(k, devices per member)`; design 4.6.

use sshub_sync_proto::team::Preset;

pub fn defaults(p: Preset) -> (u8, u8) {
    match p {
        Preset::Solo | Preset::Small => (1, 4),
        Preset::Company => (2, 4),
    }
}
