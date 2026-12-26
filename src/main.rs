mod cli;

fn main() -> std::process::ExitCode {
    #[cfg(unix)]
    // SAFETY: set the process mask before starting any threads.
    unsafe {
        libc::umask(0o077);
    }
    std::process::ExitCode::from(cli::main())
}
