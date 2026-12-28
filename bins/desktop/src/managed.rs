use std::process::ExitCode;

use crate::standalone::{self, Command};

pub fn dispatch(check: bool, args: impl Iterator<Item = String>) -> ExitCode {
    let args: Vec<_> = args.collect();
    let [a, first, b, second] = args.as_slice() else {
        return usage();
    };
    let (home, source) = match (a.as_str(), b.as_str()) {
        ("-d", "-f") => (first, second),
        ("-f", "-d") => (second, first),
        _ => return usage(),
    };
    if home.trim().is_empty() || source.trim().is_empty() {
        return usage();
    }
    let Ok(source) = std::path::absolute(source) else {
        return usage();
    };
    if check {
        return super::block_on(|| async {
            match concord_engine::ops::check_android_service(source.to_string_lossy().into_owned())
                .await
            {
                Ok(warnings) => {
                    println!("{}", serde_json::json!({ "warnings": warnings }));
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("[ERROR] {error}");
                    ExitCode::FAILURE
                }
            }
        });
    }
    let Ok(Command::Run(mut options)) = standalone::parse(args) else {
        return usage();
    };
    // The host owns its profiles, including any config.yaml in the supplied directory.
    options.home.push("concord-state");
    options.managed = true;
    super::block_on(|| async {
        let control = super::control(false, true);
        standalone::run(control, options).await
    })
}

fn usage() -> ExitCode {
    eprintln!("Usage: concord [-t] -d <directory> -f <profile>");
    ExitCode::FAILURE
}
