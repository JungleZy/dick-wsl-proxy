//! Local process double for test-portable-upgrade.py. No broker, WSL or network access.
use std::env;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::process::{self, Command, Stdio};

const VERSION: &str = env!("FIXTURE_VERSION");

fn record(action: &str) {
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(env::var_os("FIXTURE_LOG").unwrap())
        .unwrap();
    writeln!(log, "{action} {VERSION}").unwrap();
}

fn main() {
    let exe = env::current_exe().unwrap();
    let name = exe.file_name().unwrap().to_str().unwrap();
    let mut input = String::new();
    match (name, env::args().nth(1).as_deref()) {
        (_, Some("--exited-pid")) => println!("{}", process::id()),
        ("wsl-proxy-desktop.exe", Some("--handoff")) => {
            // The installed helper makes and launches its independent worker.
            // Keep this image live until the test releases our input pipe.
            io::stdin().read_line(&mut input).unwrap();
            let created: u64 = input.trim().parse().unwrap();
            record("handoff");
            Command::new(exe.with_file_name("wsl-proxy-installer.exe"))
                .arg("--upgrade-helper")
                .args(env::args_os().skip(2))
                .arg("--desktop-pid")
                .arg(process::id().to_string())
                .arg("--desktop-created")
                .arg(created.to_string())
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
            io::stdin().read_line(&mut input).unwrap();
        }
        ("wsl-proxy-desktop.exe", Some("--reopen")) => {
            record("reopened");
            io::stdin().read_line(&mut input).unwrap();
        }
        ("wsl-proxy-desktop.exe", None) => record("desktop"),
        ("wsl-proxy-desktop.exe", Some("--tray")) => record("tray"),
        ("wsl-proxyctl.exe", Some("--version")) => println!("wsl-proxyctl {VERSION}"),
        ("wsl-proxyctl.exe", Some("status")) => {
            println!(r#"{{"code":"controller_busy"}}"#);
            process::exit(3);
        }
        ("wsl-proxyctl.exe", Some("rpc")) => {
            io::stdin().read_line(&mut input).unwrap();
            match input.trim() {
                r#"{"command":"status"}"# => {
                    record("status");
                    if env::var_os("FIXTURE_BUSY").is_some() {
                        println!(
                            r#"{{"sessions":[{{"phase":"forwarding_managed","active_target":"fixture","config_generation":1,"operation_generation":1}}]}}"#
                        );
                    } else {
                        println!(r#"{{"sessions":[]}}"#);
                    }
                }
                r#"{"command":"shutdown_daemon"}"# => {
                    record("shutdown");
                    println!(r#"{{"shutdown":true}}"#);
                }
                _ => panic!("unexpected RPC"),
            }
        }
        ("wsl-proxyctl.exe", Some("maintenance")) => {
            record("maintenance");
            println!(
                r#"{{"maintenance":true,"protocol":2,"phase":"idle","version":"{VERSION}","pid":{}}}"#,
                process::id()
            );
            io::stdout().flush().unwrap();
            io::stdin().read_line(&mut input).unwrap();
            assert_eq!(input.trim(), "release");
            record("release");
        }
        _ => panic!("unexpected fixture invocation"),
    }
}
