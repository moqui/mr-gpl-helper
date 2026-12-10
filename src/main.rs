/*
 * This file is part of mr-gpl-helper.
 *
 * mr-gpl-helper is free software: you can redistribute it and/or modify it under the terms of the GNU General Public
 * License as published by the Free Software Foundation, version 3.
 *
 * mr-gpl-helper is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied
 * warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License along with mr-gpl-helper. If not, see
 * <https://www.gnu.org/licenses/>.
 */

//! The `moqui-gpl-helper` command, this repository's executable: one subcommand per helper. mr-moqui starts it (conf
//! `chat/mesh@helper-command`, `media@helper-command`) and speaks JSON lines to it on standard input and output;
//! standard error is its log.

use std::sync::Arc;
use std::time::Duration;

use argh::FromArgs;
use mr_gpl_helper::meshtastic::link::{Connector, SerialConnector, TcpConnector};
use mr_gpl_helper::meshtastic::{self, Options};

/// Helper programs for mr-moqui that carry GPL dependencies mr-moqui does not link.
#[derive(FromArgs)]
struct Args {
    #[argh(subcommand)]
    command: Command,
}

#[derive(FromArgs)]
#[argh(subcommand)]
enum Command {
    Meshtastic(MeshtasticArgs),
    #[cfg(feature = "ffmpeg")]
    Media(MediaArgs),
}

/// Drive a radio running Meshtastic over USB serial or TCP, speaking mr-moqui's mesh helper protocol (JSON lines) on
/// standard input and output. Exits when standard input closes.
#[derive(FromArgs)]
#[argh(subcommand, name = "meshtastic")]
struct MeshtasticArgs {
    /// the radio's serial port, at 115200 baud (/dev/ttyACM0, /dev/ttyUSB0, COM3)
    #[argh(option)]
    serial: Option<String>,
    /// the radio's TCP address: host, host:port or [v6]:port (port 4403 by default)
    #[argh(option)]
    tcp: Option<String>,
    /// seconds a direct message waits for its acknowledgement before it is reported (default 120)
    #[argh(option, default = "120")]
    ack_timeout: u64,
    /// log debug lines on standard error too
    #[argh(switch, short = 'v')]
    verbose: bool,
}

/// Probe, thumbnail and transcode media with FFmpeg, speaking mr-moqui's media helper protocol (JSON lines) on
/// standard input and output, one job at a time. Exits when standard input closes.
#[cfg(feature = "ffmpeg")]
#[derive(FromArgs)]
#[argh(subcommand, name = "media")]
struct MediaArgs {
    /// a directory every job's directories lie within; on Linux the helper holds itself to these with Landlock
    /// before it reads anything (may be given more than once)
    #[argh(option)]
    root: Vec<String>,
    /// log debug lines, and FFmpeg's own errors, on standard error too
    #[argh(switch, short = 'v')]
    verbose: bool,
}

fn main() {
    let args: Args = argh::from_env();
    let code = match args.command {
        Command::Meshtastic(args) => run_meshtastic(args),
        #[cfg(feature = "ffmpeg")]
        Command::Media(args) => run_media(args),
    };
    // The radio's reader thread may still be blocked in a read; the process ends here regardless.
    std::process::exit(code);
}

fn run_meshtastic(args: MeshtasticArgs) -> i32 {
    mr_gpl_helper::log::set_verbose(args.verbose);
    let connector: Arc<dyn Connector> = match (&args.serial, &args.tcp) {
        (Some(path), None) => Arc::new(SerialConnector::new(path)),
        (None, Some(target)) => match TcpConnector::parse(target) {
            Ok(connector) => Arc::new(connector),
            Err(err) => {
                eprintln!("moqui-gpl-helper meshtastic: {err}");
                return 1;
            }
        },
        _ => {
            eprintln!("moqui-gpl-helper meshtastic: give one of --serial <path> or --tcp <host[:port]>");
            return 1;
        }
    };
    if args.ack_timeout == 0 || args.ack_timeout > 3600 {
        eprintln!("moqui-gpl-helper meshtastic: --ack-timeout is 1 to 3600 seconds");
        return 1;
    }
    let options = Options {
        ack_timeout: Duration::from_secs(args.ack_timeout),
        ..Options::default()
    };
    let exit = meshtastic::run(
        connector,
        options,
        Box::new(std::io::stdin()),
        Box::new(std::io::stdout()),
    );
    exit.code()
}

#[cfg(feature = "ffmpeg")]
fn run_media(args: MediaArgs) -> i32 {
    use mr_gpl_helper::media;
    mr_gpl_helper::log::set_verbose(args.verbose);
    let mut roots = Vec::new();
    for root in &args.root {
        match std::fs::canonicalize(root) {
            Ok(path) if path.is_dir() => roots.push(path),
            _ => {
                eprintln!("moqui-gpl-helper media: --root is an existing directory");
                return 1;
            }
        }
    }
    // SVT-AV1 (an admin's AV1 preset) logs its banner and settings unless told errors only, and would log to a file
    // SVT_LOG_FILE named. Set before any thread starts.
    std::env::set_var("SVT_LOG", "1");
    std::env::remove_var("SVT_LOG_FILE");
    // Before anything is read: Landlock holds this thread and every thread started after it.
    if !roots.is_empty() {
        match media::sandbox::restrict(&roots) {
            Ok((true, how)) => mr_gpl_helper::info!("held to {} root(s) by Landlock: {how}", roots.len()),
            Ok((false, how)) => mr_gpl_helper::warn!("not held to its roots by Landlock: {how}"),
            Err(err) => mr_gpl_helper::warn!("not held to its roots by Landlock: {err}"),
        }
    } else if cfg!(target_os = "linux") {
        mr_gpl_helper::warn!("no --root given: jobs are held by the path checks alone, not by Landlock");
    }
    media::init(args.verbose);
    let options = media::Options {
        roots,
        ..media::Options::default()
    };
    let exit = media::run(options, Box::new(std::io::stdin()), Box::new(std::io::stdout()));
    exit.code()
}
