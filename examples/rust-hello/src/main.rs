//! EXAMPLE command extension (see Cargo.toml): `greet [name]`, the smallest use of the core's SDK.
//! The dispatch and the `commands.tsv` rows come from `#[command]`; `cargo run -- --commands-tsv` prints the rows.
use hobnix_pkg_command::{command, commands, Args, Commands, Ctx, Failure, Success};
use serde_json::json;
use std::io::Write as _;
use std::process::ExitCode;

#[derive(Args)]
struct GreetArgs {
    /// who to greet (default: world)
    name: Option<String>,
}

#[command(
    name = "greet",
    reads,
    help = "greet someone",
    help_de = "grüßt jemanden"
)]
fn greet(_ctx: &dyn Ctx, GreetArgs { name }: GreetArgs) -> Result<Success, Failure> {
    let greeting = format!("hello {}", name.as_deref().unwrap_or("world"));
    Ok(Success::data(json!({ "greeting": greeting })).with_text(greeting))
}

fn table() -> Commands {
    commands!(package = "rust-hello", script = "@/bin/rust-hello", greet)
}

fn main() -> ExitCode {
    // for the author, never used by the core (it starts the program without arguments)
    if std::env::args().nth(1).as_deref() == Some("--commands-tsv") {
        return match std::io::stdout().write_all(table().tsv().as_bytes()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    table().run()
}

#[cfg(test)]
mod tests {
    #[test]
    fn commands_tsv_matches_the_code() {
        let checked = super::table().check(include_str!("../commands.tsv"));
        assert!(checked.is_ok(), "{checked:?}");
    }
}
