#![cfg_attr(windows, windows_subsystem = "windows")]

use bitlumen::ca_bundle::init_process_ssl_cert_env;
use bitlumen::cli::{parse_cli_args, run_info, run_reset_password, CliAction};
use bitlumen::config::BITLUMEN_VERSION;
use bitlumen::startup::run_until_ctrl_c;

fn attach_console_if_windows() {
    #[cfg(windows)]
    bitlumen::windows_tray::attach_parent_console();
}

fn main() {
    let (cfg, headless) = match parse_cli_args(std::env::args()) {
        Ok(CliAction::Version) => {
            attach_console_if_windows();
            println!("{BITLUMEN_VERSION}");
            return;
        }
        Ok(CliAction::Info(target)) => {
            attach_console_if_windows();
            if let Err(err) = run_info(&target) {
                eprintln!("[bitlumen] {err}");
                std::process::exit(1);
            }
            return;
        }
        Ok(CliAction::ResetPassword { target, mode }) => {
            attach_console_if_windows();
            if let Err(err) = run_reset_password(&target, mode) {
                eprintln!("[bitlumen] {err}");
                std::process::exit(1);
            }
            return;
        }
        Ok(CliAction::Run { cfg, headless }) => {
            if headless {
                attach_console_if_windows();
            }
            (*cfg, headless)
        }
        Err(err) => {
            attach_console_if_windows();
            eprintln!("[bitlumen] {err}");
            std::process::exit(2);
        }
    };

    if let Err(err) = init_process_ssl_cert_env(&cfg.data_dir) {
        eprintln!("[bitlumen] ca-bundle warning: {err}");
    }

    #[cfg(windows)]
    if !headless {
        if let Err(err) = bitlumen::windows_tray::run(cfg) {
            eprintln!("[bitlumen] tray failed: {err}");
            std::process::exit(1);
        }
        return;
    }

    let _ = headless;
    if let Err(err) = run_until_ctrl_c(cfg) {
        eprintln!("[bitlumen] startup failed: {err}");
        std::process::exit(1);
    }
}
