use std::path::Path;
use std::process::ExitCode;

use crate::standalone::{self, Command};

pub fn dispatch(check: bool, args: impl Iterator<Item = String>) -> ExitCode {
    let args: Vec<_> = args.collect();
    let [dir, home, file, source] = args.as_slice() else {
        return usage();
    };
    if dir != "-d"
        || file != "-f"
        || !Path::new(home).is_absolute()
        || !Path::new(source).is_absolute()
    {
        return usage();
    }
    if check {
        return super::block_on(|| async {
            match concord_engine::ops::check_android_service(source.clone()).await {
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
    eprintln!("Usage: concord [-t] -d <absolute directory> -f <absolute profile>");
    ExitCode::FAILURE
}
