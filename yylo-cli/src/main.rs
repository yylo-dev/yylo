use std::env;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    match yylo::commands::run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("yylo: {err}");
            ExitCode::from(1)
        }
    }
}
