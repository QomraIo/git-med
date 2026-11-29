mod core;
mod files;
pub mod remote;
mod tester;
mod views;

use core::add::add;
use core::auth::{login, logout, whoami};
use core::branch::branch;
use core::clone::clone;
use core::commit::commit;
use core::init::init;
use core::merge::merge;
use core::mix::mix;
use core::pull::pull;
use core::push::push;
use core::remote::remote;
use core::view::view;
use std::env;
use tester::generate::generate;

fn version_string() -> String {
    format!("git-med {}", env!("CARGO_PKG_VERSION"))
}

fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() == 1 {
        println!("No commands provided");
        return;
    }

    let command = &args[1];

    match command.as_str() {
        "init" => init(&args),
        "add" => add(&args),
        "commit" => commit(&args),
        "branch" => branch(&args),
        "remote" => remote(&args),
        "view" => view(&args),
        "clone" => clone(&args),
        "push" => push(&args),
        "pull" => pull(&args),
        "merge" => merge(&args),
        "mix" => mix(&args),
        "login" => login(&args),
        "logout" => logout(&args),
        "whoami" => whoami(&args),
        "generate" => generate(&args),
        "version" | "--version" | "-V" | "-v" => println!("{}", version_string()),
        _ => println!("Unknown command: {}", command),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_string_matches_cargo_pkg_version() {
        let expected = format!("git-med {}", env!("CARGO_PKG_VERSION"));
        assert_eq!(version_string(), expected);
        assert!(version_string().starts_with("git-med "));
    }
}
