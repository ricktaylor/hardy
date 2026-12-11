use std::{
    fs::read,
    io::{Read as _, stdin},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use hardy_async::{TaskPool, signal::listen_for_cancel};
use hardy_bpa::{
    Bytes,
    bpa::BpaRegistration as _,
    services::{Error, SendOptions},
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use self::application::{Application, Outcome, Reason};
use crate::{
    duration::{format_duration, parse_duration},
    exit::{self, Code},
    node::{self, Endpoint, Source, Transport},
    verbosity::Verbosity,
};

mod application;

// The wait applied when reports are requested and --wait is not given.
const DEFAULT_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitCode {
    // The bundle was sent and no other node reported deleting it
    Success = 0,
    // Another node reported deleting the bundle
    Deleted = 1,
    // The bundle never left this node, or the peer could not be reached
    Error = 2,
    // Ctrl+C arrived before the bundle's fate was known
    Interrupted = 130,
}

impl From<ExitCode> for i32 {
    fn from(code: ExitCode) -> Self {
        code as Self
    }
}

impl Code for ExitCode {
    const ERROR: Self = Self::Error;
}

/// A status report kind `--report` names (RFC 9171 Section 4.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Report {
    Received,
    Forwarded,
    Delivered,
    Deleted,
    All,
}

/// The status reports a bundle requests, one flag per kind.
///
/// `--report all` is a way of naming every kind at once rather than a kind
/// of its own, so it is resolved here and nothing downstream can ask whether
/// a bundle requested it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Reports {
    reception: bool,
    forwarding: bool,
    delivery: bool,
    deletion: bool,
}

impl Reports {
    fn any(self) -> bool {
        self.reception || self.forwarding || self.delivery || self.deletion
    }
}

impl FromIterator<Report> for Reports {
    fn from_iter<I: IntoIterator<Item = Report>>(kinds: I) -> Self {
        kinds
            .into_iter()
            .fold(Self::default(), |reports, kind| match kind {
                Report::Received => Self {
                    reception: true,
                    ..reports
                },
                Report::Forwarded => Self {
                    forwarding: true,
                    ..reports
                },
                Report::Delivered => Self {
                    delivery: true,
                    ..reports
                },
                Report::Deleted => Self {
                    deletion: true,
                    ..reports
                },
                Report::All => Self {
                    reception: true,
                    forwarding: true,
                    delivery: true,
                    deletion: true,
                },
            })
    }
}

/// Send one bundle to a destination endpoint and report its fate.
///
/// Embeds a minimal BPA and establishes a CLA connection to the peer node
/// (TCPCLv4 by default, or a gRPC CLA via --cla), sends one bundle, then
/// waits until the bundle is reported delivered or deleted, a bundle is
/// delivered to the source endpoint, the wait expires, or Ctrl+C. A node
/// generates a status report only when it has status reporting enabled and
/// the bundle requested that kind with --report.
#[derive(Parser, Debug)]
#[command(about, long_about = None)]
pub struct Command {
    /// Source EID, naming a service [default: a random ipn endpoint]
    #[arg(short = 'S', long, default_value_t = Source::random(), hide_default_value = true)]
    source: Source,

    /// Bundle lifetime (e.g. `1h`, `2d`)
    #[arg(short, long, value_name = "DUR", default_value = "1h", value_parser = parse_duration)]
    lifetime: Duration,

    /// Status report kind to request, given once per kind
    #[arg(short, long, value_name = "KIND", value_enum)]
    report: Vec<Report>,

    /// Time to wait for reports or a reply after sending (e.g. `10s`)
    /// [default: 10s with --report, otherwise none]
    #[arg(short = 'W', long, value_name = "DUR", value_parser = parse_duration)]
    wait: Option<Duration>,

    /// Set the "do not fragment" bundle processing control flag
    #[arg(long)]
    do_not_fragment: bool,

    /// Verbose output [trace, debug, info, warn, error]
    #[arg(short, long, value_name = "LEVEL", num_args = 0..=1, require_equals = true, default_missing_value = "info")]
    verbose: Option<Verbosity>,

    /// Payload text [default: an empty payload]
    #[arg(short = 'p', long = "payload", value_name = "TEXT")]
    text: Option<String>,

    /// Read the payload from a file (`-` for stdin)
    #[arg(short, long, value_name = "PATH", conflicts_with = "text")]
    file: Option<PathBuf>,

    /// Destination EID
    destination: Endpoint,

    #[command(flatten)]
    node: node::Options,
}

impl Command {
    fn payload(&self) -> anyhow::Result<Bytes> {
        let Some(path) = &self.file else {
            return Ok(self.text.clone().unwrap_or_default().into_bytes().into());
        };

        if path.as_os_str() == "-" {
            let mut payload = Vec::new();
            stdin()
                .read_to_end(&mut payload)
                .context("Failed to read standard input")?;
            return Ok(payload.into());
        }

        Ok(read(path)
            .with_context(|| format!("Failed to read '{}'", path.display()))?
            .into())
    }

    fn reports(&self) -> Reports {
        self.report.iter().copied().collect()
    }

    fn send_options(&self) -> Option<SendOptions> {
        let reports = self.reports();
        let options = SendOptions {
            do_not_fragment: self.do_not_fragment,
            report_status_time: reports.any(),
            notify_reception: reports.reception,
            notify_forwarding: reports.forwarding,
            notify_delivery: reports.delivery,
            notify_deletion: reports.deletion,
            ..SendOptions::default()
        };
        // A bundle that asks for nothing carries no options at all, leaving
        // the BPA its own defaults rather than this command's idea of them.
        (options != SendOptions::default()).then_some(options)
    }

    // How long to wait for the bundle's fate, when there is anything to
    // wait for: nothing is awaited unless a report was asked for, since the
    // send is complete once the BPA has taken the bundle, and a wait of no
    // time is a wait asked for and already over.
    fn wait(&self) -> Option<Duration> {
        match self.wait {
            Some(wait) => (!wait.is_zero()).then_some(wait),
            None => self.reports().any().then_some(DEFAULT_WAIT),
        }
    }

    // The news that the bundle never left this node, so the peer's handling
    // of it is still untested. The usual cause is a destination only the
    // catch-all route matched, which --via settles.
    fn never_left(&self) -> &'static str {
        if self.node.via().is_some() {
            "The bundle never left this node."
        } else {
            "The bundle never left this node. Give --via to route it through the peer."
        }
    }

    pub fn exec(self) -> ! {
        // Settled before anything is built: arguments that name no reachable
        // peer are an argument error, not a connection failure.
        let transport = ExitCode::or_fail(self.node.transport());

        // Both payload doors are blocking reads, and stdin waits on whoever
        // is writing it, so the payload is in hand before the runtime starts.
        let payload = ExitCode::or_fail(self.payload());

        exit::run(self.verbose, exec_async(&self, &transport, payload))
    }
}

async fn exec_async(
    args: &Command,
    transport: &Transport,
    payload: Bytes,
) -> anyhow::Result<ExitCode> {
    let node = args
        .node
        .start(args.source.node(), transport, &args.destination)
        .await?;

    // Installed once the peer answers, not before: the dial retries for a
    // while against an address that never answers, and a Ctrl+C in that
    // window has to stop the command rather than be noted and the bundle
    // sent anyway.
    let tasks = TaskPool::new();
    listen_for_cancel(&tasks);

    // Every path from here shuts the node down, so a failure to register
    // leaves no BPA running behind the error.
    let application = Arc::new(Application::new(args.source.node().clone()));
    let exit_code = match node
        .bpa()
        .register_application(args.source.service().clone(), application.clone())
        .await
    {
        Ok(_) => send(args, &application, payload, tasks.cancel_token()).await,
        Err(e) => Err(e).with_context(|| format!("Failed to register as {}", args.source)),
    };

    node.shutdown().await;
    tasks.shutdown().await;

    exit_code
}

async fn send(
    args: &Command,
    application: &Application,
    payload: Bytes,
    cancel: &CancellationToken,
) -> anyhow::Result<ExitCode> {
    if let Err(e) = application
        .send(
            args.destination.eid().clone(),
            payload,
            args.lifetime,
            args.send_options(),
        )
        .await
    {
        // A bundle the BPA drops at the originate door — by a Drop route or
        // an origination check — never reaches a hop that could report it.
        // That is this node's own verdict, not the peer's, so it leaves the
        // peer's handling of such a bundle untested and is an error here.
        let Error::Dropped(reason) = e else {
            return Err(e).context("Failed to send");
        };
        println!("Dropped{}", Reason(reason));
        eprintln!("{}", args.never_left());
        return Ok(ExitCode::Error);
    }

    let Some(wait) = args.wait() else {
        return Ok(ExitCode::Success);
    };

    // Without a report requested, a bundle delivered in reply is the only
    // event that can end the wait.
    let (awaited, nothing_came) = if args.reports().any() {
        ("status reports", "No report of delivery or deletion")
    } else {
        ("a reply", "No reply")
    };
    println!("Waiting up to {} for {awaited}...", format_duration(wait));

    Ok(tokio::select! {
        outcome = timeout(wait, application.resolved()) => match outcome {
            Ok(Outcome::Deleted) => ExitCode::Deleted,
            Ok(Outcome::DeletedHere) => {
                eprintln!("{}", args.never_left());
                ExitCode::Error
            }
            Ok(Outcome::Delivered | Outcome::Reply) => ExitCode::Success,
            Err(_) => {
                println!("{nothing_came} within {}", format_duration(wait));
                ExitCode::Success
            }
        },
        () = cancel.cancelled() => ExitCode::Interrupted,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, ErrorKind},
        iter::empty,
    };

    use clap::Parser as _;

    use super::{Command, DEFAULT_WAIT, Duration, Report, Reports, SendOptions};

    // `bp send DESTINATION PEER`, with whatever the case under test adds.
    fn command(options: &[&str]) -> Command {
        Command::try_parse_from(
            ["send"]
                .iter()
                .chain(options)
                .chain(["ipn:2.7", "127.0.0.1:4556"].iter()),
        )
        .expect("the arguments parse")
    }

    #[test]
    fn each_report_kind_names_its_own() {
        for (kind, reports) in [
            (
                Report::Received,
                Reports {
                    reception: true,
                    ..Reports::default()
                },
            ),
            (
                Report::Forwarded,
                Reports {
                    forwarding: true,
                    ..Reports::default()
                },
            ),
            (
                Report::Delivered,
                Reports {
                    delivery: true,
                    ..Reports::default()
                },
            ),
            (
                Report::Deleted,
                Reports {
                    deletion: true,
                    ..Reports::default()
                },
            ),
        ] {
            assert_eq!([kind].into_iter().collect::<Reports>(), reports, "{kind:?}");
        }
    }

    #[test]
    fn report_all_names_every_kind() {
        assert_eq!(
            [Report::All].into_iter().collect::<Reports>(),
            Reports {
                reception: true,
                forwarding: true,
                delivery: true,
                deletion: true,
            }
        );
    }

    #[test]
    fn report_kinds_accumulate() {
        assert_eq!(
            [Report::Forwarded, Report::Deleted]
                .into_iter()
                .collect::<Reports>(),
            Reports {
                reception: false,
                forwarding: true,
                delivery: false,
                deletion: true,
            }
        );
    }

    #[test]
    fn no_report_is_requested_by_default() {
        assert!(!empty::<Report>().collect::<Reports>().any());
    }

    // A report asked for is waited on, since a report is the only thing that
    // can answer; without one there is nothing to wait for, and a wait of no
    // time is the same as none.
    #[test]
    fn only_a_report_or_an_explicit_wait_is_waited_on() {
        assert_eq!(command(&[]).wait(), None);
        assert_eq!(command(&["-r", "deleted"]).wait(), Some(DEFAULT_WAIT));
        assert_eq!(
            command(&["-W", "30s"]).wait(),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            command(&["-r", "deleted", "-W", "90s"]).wait(),
            Some(Duration::from_secs(90))
        );
        assert_eq!(command(&["-W", "0s"]).wait(), None);
    }

    // A bundle that asks for nothing carries no send options at all, leaving
    // the BPA its own defaults rather than this command's idea of them.
    #[test]
    fn a_bundle_asking_for_nothing_carries_no_options() {
        assert_eq!(command(&[]).send_options(), None);
        assert_eq!(
            command(&["-r", "delivered"]).send_options(),
            Some(SendOptions {
                report_status_time: true,
                notify_delivery: true,
                ..SendOptions::default()
            })
        );
        assert_eq!(
            command(&["--do-not-fragment"]).send_options(),
            Some(SendOptions {
                do_not_fragment: true,
                ..SendOptions::default()
            })
        );
    }

    // The payload is the text given to --payload, and an empty one when
    // neither door is used.
    #[test]
    fn the_payload_is_the_text_or_nothing() {
        assert_eq!(command(&["-p", "hello"]).payload().unwrap(), "hello");
        assert!(command(&[]).payload().unwrap().is_empty());
    }

    // A file that cannot be read is named in the error, since the command
    // line is where the mistake was made.
    #[test]
    fn a_payload_file_that_cannot_be_read_is_named() {
        let error = command(&["-f", "no-such-payload"]).payload().unwrap_err();
        assert_eq!(error.to_string(), "Failed to read 'no-such-payload'");
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(ErrorKind::NotFound)
        );
    }

    // A bundle the peer never saw says so, and the usual cause is a
    // destination only the catch-all route matched, which --via settles.
    #[test]
    fn the_news_that_a_bundle_never_left_names_via_only_when_it_is_missing() {
        assert_eq!(
            command(&[]).never_left(),
            "The bundle never left this node. Give --via to route it through the peer."
        );
        assert_eq!(
            command(&["--via", "ipn:2.0"]).never_left(),
            "The bundle never left this node."
        );
    }
}
