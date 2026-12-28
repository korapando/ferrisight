//! Generate `contrib/ferrisight.1` from the clap definition.
//!
//! `just man` (or `cargo run --example gen-man`) rewrites the page and the
//! result is committed. Generated rather than hand-written so it cannot drift
//! from `--help`: a man page that documents a flag which no longer exists is a
//! bug report waiting to happen, and there are enough flags here that keeping
//! two copies in step by hand would not last.
//!
//! An example rather than a `build.rs`: nothing about a normal build should
//! depend on writing files into the source tree, and a first-time `cargo
//! install` should not pay for documentation it will not read.

use std::path::Path;

use clap::CommandFactory;

fn main() -> std::io::Result<()> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("contrib/ferrisight.1");
    let mut command = ferrisight::cli::Cli::command();
    command.build();

    let mut page = Vec::new();
    clap_mangen::Man::new(command)
        .title("FERRISIGHT")
        .section("1")
        .manual("Ferrisight Manual")
        .render(&mut page)?;

    // A few things clap cannot know: where the config lives, what the
    // environment overrides are, and where to look next.
    let extra = r#".SH FILES
.TP
.I ~/.config/ferrisight/ferrisight.toml
Optional configuration. Every key is optional and falls back to a built-in
default; a malformed file is reported and ignored rather than fatal. An
annotated example ships as
.I contrib/ferrisight.toml
in the source tree. Override the path with
.B --config\&.
.TP
.I ~/.local/share/ferrisight/
Persisted state: recorded history rings, learned baselines, and black-box
dumps written with the
.B W
key.
.TP
.I ~/.config/ferrisight/session.json
TUI layout and view state, written on a clean exit.
.SH ENVIRONMENT
.TP
.B FERRISIGHT_TOKEN
Token required on every API and web-UI request, equivalent to
.B --token\&.
Preferred over the flag, because a secret passed as an argument appears in the
process list that this program's own API publishes.
.SH EXIT STATUS
.B --check
exits 0 when healthy, 1 when strained and 2 when critical, for use from a
monitoring script. Every other mode exits 0 unless it failed to start.
.SH SEE ALSO
.BR top (1),
.BR htop (1),
.BR glances (1)
.PP
Full documentation, including the JSON snapshot contract and the REST API
surface, at
.UR https://github.com/korapando/ferrisight
.UE .
"#;

    let mut text = String::from_utf8(page).expect("clap_mangen emits UTF-8");
    text.push_str(extra);
    std::fs::write(&out, text)?;
    println!("wrote {}", out.display());
    Ok(())
}
