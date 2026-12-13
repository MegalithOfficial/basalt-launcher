use std::{env, io, process::ExitCode};

fn main() -> io::Result<ExitCode> {
    let mut args = env::args_os().skip(1);
    match (
        args.next().as_deref().and_then(|arg| arg.to_str()),
        args.next(),
    ) {
        (Some("--data-dir"), None) => println!("{}", basalt_platform::data_dir()?.display()),
        (Some("-h" | "--help"), None) => println!("Usage: basalt-cli --data-dir"),
        _ => {
            eprintln!("Usage: basalt-cli --data-dir");
            return Ok(ExitCode::FAILURE);
        }
    }
    Ok(ExitCode::SUCCESS)
}
