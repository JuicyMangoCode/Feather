// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! `featherctl`: drive a running Feather recorder from a terminal or a script.
//!
//! Prints replies and events as pretty JSON on stdout, errors on stderr, and exits non-zero
//! when the call failed, so scripts can rely on the exit code.

#![forbid(unsafe_code)]
#![expect(clippy::print_stdout, reason = "printing replies is the whole job")]

use std::process::ExitCode;

use feather_core::Config;
use feather_core::client::{Client, ClientError, default_connection_file};
use feather_core::control::Request;

const USAGE: &str = "\
usage: featherctl <command>

  status          what the recorder is doing
  save            save a clip now (same as the hotkey)
  clips           saved clips, newest first
  config          the config in effect
  set-config F    apply the TOML config file F (validated before anything changes)
  watch           print events until interrupted
  quit            stop the recorder (clips being written are finished first)
  autostart on|off  start Feather when you sign in to Windows, or stop doing so
  windows         running programs' windows, and whether each would be recorded
  add EXE         record EXE (for example Hades.exe) from now on
  never EXE       never record EXE, even if listed or detected
  record start|stop  start or stop recording the current game until stopped";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let request = parse(args)?;
    let file = default_connection_file().ok_or("LOCALAPPDATA is not set")?;
    let mut client = Client::connect(&file).map_err(describe)?;
    if matches!(request, Request::Subscribe) {
        client.subscribe().map_err(describe)?;
        loop {
            if let Some(event) = client.next_event(None).map_err(describe)? {
                print_json(&event)?;
            }
        }
    }
    let answer = client.call(request).map_err(describe)?;
    print_json(&answer)
}

fn parse(args: &[String]) -> Result<Request, String> {
    let request = match args {
        [command] if command == "status" => Request::GetStatus,
        [command] if command == "save" => Request::SaveClip,
        [command] if command == "clips" => Request::ListClips,
        [command] if command == "config" => Request::GetConfig,
        [command] if command == "watch" => Request::Subscribe,
        [command] if command == "quit" => Request::Quit,
        [command, state] if command == "autostart" && (state == "on" || state == "off") => {
            Request::SetStartWithWindows {
                enabled: state == "on",
            }
        }
        [command] if command == "windows" => Request::ListWindows,
        [command, action] if command == "record" && action == "start" => Request::StartRecording,
        [command, action] if command == "record" && action == "stop" => Request::StopRecording,
        [command, exe] if command == "add" => Request::AddGame { exe: exe.clone() },
        [command, exe] if command == "never" => Request::NeverRecord { exe: exe.clone() },
        [command, file] if command == "set-config" => {
            let text = std::fs::read_to_string(file).map_err(|e| format!("reading {file}: {e}"))?;
            let config = Config::from_toml(&text)
                .map_err(|e| format!("{file} is not a valid config: {e}"))?;
            Request::SetConfig(Box::new(config))
        }
        _ => return Err(USAGE.to_owned()),
    };
    Ok(request)
}

fn describe(error: ClientError) -> String {
    match error {
        ClientError::Remote(failure) => {
            let code = serde_json::to_value(failure.code)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            format!("{code}: {}", failure.message)
        }
        other => other.to_string(),
    }
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_and_rejects_the_rest() {
        assert_eq!(parse(&["status".into()]), Ok(Request::GetStatus));
        assert_eq!(parse(&["save".into()]), Ok(Request::SaveClip));
        assert_eq!(
            parse(&["record".into(), "start".into()]),
            Ok(Request::StartRecording)
        );
        assert_eq!(
            parse(&["record".into(), "stop".into()]),
            Ok(Request::StopRecording)
        );
        assert!(parse(&["record".into(), "maybe".into()]).is_err());
        assert_eq!(
            parse(&["autostart".into(), "on".into()]),
            Ok(Request::SetStartWithWindows { enabled: true })
        );
        assert_eq!(
            parse(&["autostart".into(), "off".into()]),
            Ok(Request::SetStartWithWindows { enabled: false })
        );
        assert!(parse(&["autostart".into(), "maybe".into()]).is_err());
        assert_eq!(parse(&["windows".into()]), Ok(Request::ListWindows));
        assert_eq!(
            parse(&["add".into(), "Hades.exe".into()]),
            Ok(Request::AddGame {
                exe: "Hades.exe".into()
            })
        );
        assert_eq!(
            parse(&["never".into(), "Steam.exe".into()]),
            Ok(Request::NeverRecord {
                exe: "Steam.exe".into()
            })
        );
        assert!(parse(&[]).is_err());
        assert!(parse(&["status".into(), "extra".into()]).is_err());
        assert!(parse(&["set-config".into(), "/definitely/missing.toml".into()]).is_err());
    }
}
