mod app;
mod config;
mod design;
mod editor;
mod events;
mod evidence;
mod import;
mod keys;
mod log;
mod metrics;
mod script;
mod session;
mod sftp;
mod shell;
mod terminal;
mod trigger;
mod update;

use app::BlazarApp;
use eframe::egui;

fn main() -> eframe::Result {
    // Hidden helper used by SSH_ASKPASS. It prints the saved password for a
    // profile and exits, so the secret never appears in the environment or
    // in a command line of the ssh child process.
    if std::env::args().nth(1).as_deref() == Some("--askpass") {
        let profile_name = std::env::args().nth(2).unwrap_or_default();
        let prompt = std::env::args().nth(3).unwrap_or_default();
        let lower = prompt.to_lowercase();
        let password_prompt =
            lower.is_empty() || lower.contains("password") || lower.contains("пароль");
        let other_prompt = lower.contains("passphrase")
            || lower.contains("yes/no")
            || lower.contains("continue connecting")
            || lower.contains("fingerprint")
            || lower.contains("verification")
            || lower.contains("one-time")
            || lower.contains("otp")
            || lower.contains("код");
        if !password_prompt || other_prompt {
            // Do not answer host-key confirmation, OTP, or key passphrase
            // prompts with the saved account password.
            std::process::exit(1);
        }
        let (cfg, _) = config::load_config(&config::config_dir());
        let password = cfg
            .profiles
            .iter()
            .find(|profile| profile.name == profile_name)
            .and_then(|profile| profile.password.clone());
        match password {
            Some(password) => {
                println!("{password}");
                std::process::exit(0);
            }
            None => {
                eprintln!("blazar: no saved password for profile {profile_name}");
                std::process::exit(1);
            }
        }
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let config_dir = config::config_dir();
    let data_dir = config::data_dir();
    config::harden_dir(&config_dir);
    config::harden_dir(&data_dir);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Blazar")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([960.0, 600.0])
            .with_decorations(false)
            .with_app_id("blazar"),
        ..Default::default()
    };
    eframe::run_native(
        "Blazar",
        options,
        Box::new(move |cc| Ok(Box::new(BlazarApp::new(cc, data_dir, config_dir)))),
    )
}
