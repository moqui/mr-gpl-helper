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

//! The `mr-gpl-helper` command: one subcommand per helper. mr-moqui starts it (conf `chat/mesh@helper-command`) and
//! speaks JSON lines to it on standard input and output; standard error is its log.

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

fn main() {
    let args: Args = argh::from_env();
    let code = match args.command {
        Command::Meshtastic(args) => run_meshtastic(args),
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
                eprintln!("mr-gpl-helper meshtastic: {err}");
                return 1;
            }
        },
        _ => {
            eprintln!("mr-gpl-helper meshtastic: give one of --serial <path> or --tcp <host[:port]>");
            return 1;
        }
    };
    if args.ack_timeout == 0 || args.ack_timeout > 3600 {
        eprintln!("mr-gpl-helper meshtastic: --ack-timeout is 1 to 3600 seconds");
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
