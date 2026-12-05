//! Standalone runner for the Native ABI v3 conformance profile.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::ffi::OsStr;
    use std::path::Path;

    use hya_backend::tool_loader::conformance::{self, HostProfile};

    const USAGE: &str = "Usage: hya-abi-v3-conformance [--host-profile full|additive|v3.0-prefix|missing-required] <CDYLIB>";

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [path] if path == "--help" => {
            println!("{USAGE}");
            return std::process::ExitCode::SUCCESS;
        }
        [path] => conformance::verify(&["--worker"], Path::new(path)),
        [flag, profile, path] if flag == "--host-profile" => {
            let profile = profile.to_str().unwrap_or_default();
            HostProfile::parse(profile)
                .and_then(|_| conformance::verify(&["--worker", profile], Path::new(path)))
        }
        [worker, rest @ ..] if worker == OsStr::new("--worker") => {
            let result = match rest {
                [path] => conformance::run_worker(Path::new(path)),
                [profile, path] => HostProfile::parse(profile.to_str().unwrap_or_default())
                    .and_then(|profile| {
                        conformance::run_worker_with_profile(Path::new(path), profile)
                    }),
                _ => Err(USAGE.into()),
            };
            return match result {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::ExitCode::from(101)
                }
            };
        }
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(()) => {
            println!("ABI v3 conformance passed");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("Native ABI v3 conformance requires a Unix host");
    std::process::ExitCode::FAILURE
}
