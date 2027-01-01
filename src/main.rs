use std::env;
use std::path::Path;

use git_med::core::{
    add, auth, branch, clone, commit, download, init, merge, mix, pull, push, remote, view,
};
use git_med::storage::RepoLayout;
use git_med::views::resolve_standard_for_repo;
use git_med::views::traits::collect_workspace_files;

fn print_help() {
    println!(
        "git-med {} — SMART v0.1.0-rc medical data version control\n\n\
         Commands:\n  \
           init [dir] [--view <SMART|DICOM|BIDS|BraTS|custom>]\n  \
           add [paths...] [--non-interactive]\n  \
           commit -m <message>\n  \
           status\n  \
           log [limit]\n  \
           branch [name]\n  \
           view [SMART|DICOM|BIDS|BraTS|<custom>] [--deid-salt <str>]\n  \
           convert --from <std> --to <std> [--deid-salt <str>] <src_dir> <dst_dir>\n  \
           validate\n  \
           merge <branch> [--left|--right]\n  \
           mix <repo::branch>... [--left|--right] [-m <msg>]\n  \
           clone [--without-lfs] [--depth <n>] <url> [dir]\n  \
           download <path1> [path2 ...] [--all] [--remote <name>] [-j <n>]\n  \
           purge <smart_path> [--reason <text>] [--remote [name]]\n  \
           remote [add|create|-v]\n  \
           push [remote] [branch]\n  \
           pull [remote] [branch]\n  \
           login | logout | whoami\n  \
           version",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    git_med::core::env_config::load_dotenv();
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_help();
        return;
    }

    match args[1].as_str() {
        "init" => init::init_cli(&args),
        "add" => add::add_cli(&args),
        "commit" => commit::commit_cli(&args),
        "status" => match commit::status_in(Path::new(".")) {
            Ok(s) => print!("{s}"),
            Err(e) => {
                eprintln!("git-med status failed: {e}");
                std::process::exit(1);
            }
        },
        "log" => {
            let limit = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(20);
            match commit::log_in(Path::new("."), limit) {
                Ok(s) => print!("{s}"),
                Err(e) => {
                    eprintln!("git-med log failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        "branch" => branch::branch_cli(&args),
        "view" => view::view_cli(&args),
        "convert" => view::convert_cli(&args),
        "validate" => {
            let root = Path::new(".");
            let layout = RepoLayout::worktree(root);
            let view_name = layout
                .read_view_name()
                .unwrap_or_else(|_| "SMART".to_string());
            let std_res = resolve_standard_for_repo(&layout, &view_name);
            let files_res = collect_workspace_files(root).map_err(|e| e.to_string());
            match (std_res, files_res) {
                (Ok(std_impl), Ok(files)) => match std_impl.is_on_standard(root, &files) {
                    Ok(rep) => {
                        println!("{}", rep.format_human());
                        if !rep.compliant {
                            std::process::exit(2);
                        }
                    }
                    Err(e) => {
                        eprintln!("git-med validate failed: {e}");
                        std::process::exit(1);
                    }
                },
                (Err(e), _) | (_, Err(e)) => {
                    eprintln!("git-med validate failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        "merge" => merge::merge_cli(&args),
        "mix" => mix::mix_cli(&args),
        "clone" => clone::clone_cli(&args),
        "download" => download::download_cli(&args),
        "purge" => git_med::core::purge::purge_cli(&args),
        "remote" => remote::remote_cli(&args),
        "push" => push::push_cli(&args),
        "pull" => pull::pull_cli(&args),
        "login" => auth::login_cli(&args),
        "logout" => auth::logout_cli(&args),
        "whoami" => auth::whoami_cli(&args),
        "version" | "--version" | "-V" | "-v" => println!("git-med {}", env!("CARGO_PKG_VERSION")),
        "--help" | "-h" | "help" => print_help(),
        other => {
            eprintln!("Unknown command: '{other}' (run `git-med --help`)");
            std::process::exit(1);
        }
    }
}
