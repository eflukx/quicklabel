//! One printer, on the network or on USB (`usb:<serial>`), Brother QL or Zebra: ql-raster's
//! [`monitor`] keeps its status and prints the jobs; this adds what is quicklabel's own.
//!
//! Working principle: a Zebra doesn't say which labels it has; they are set per printer
//! ([`Settings::zebra_media`], from the length it measured until set). Why a job didn't go
//! out comes as a [`Problem`] from ql-raster, put in the user's language here.

use ql_raster::label::Bitmap;
use ql_raster::monitor::{self, Job, Problem};
use ql_raster::{JobOptions, Media, PrinterStatus};

use crate::i18n::tf;
use crate::settings::Settings;

pub use ql_raster::monitor::State;

/// The tape or labels loaded: a Brother's as it reports, a Zebra's as set for `host`.
#[must_use]
pub fn media(status: &PrinterStatus, settings: &Settings, host: &str) -> Option<&'static Media> {
    status.loaded_media().or_else(|| {
        status
            .measured_length()
            .map(|length| settings.zebra_media(host, length))
    })
}

/// The tape loaded, when the printer at `host` is ready to print.
#[must_use]
pub fn ready_media(state: &State, settings: &Settings, host: &str) -> Option<&'static Media> {
    state
        .status()
        .filter(|status| status.is_ready())
        .and_then(|status| media(status, settings, host))
}

/// The tape loaded, in words; a Zebra's as set for `host`.
#[must_use]
pub fn media_description(status: &PrinterStatus, settings: &Settings, host: &str) -> String {
    match status {
        PrinterStatus::Brother(_) => status.media_description(),
        PrinterStatus::Zebra(_) => media(status, settings, host)
            .map(ToString::to_string)
            .unwrap_or_default(),
    }
}

/// Why a job on `host` wasn't sent, in the user's language.
#[must_use]
pub fn problem_text(host: &str, problem: &Problem) -> String {
    match problem {
        Problem::NoAnswer(_) => tf("{host} doesn't answer", &[("host", &host)]),
        Problem::NotReady(problems) => tf(
            "{host} reports {errors}",
            &[("host", &host), ("errors", &problems.join(", "))],
        ),
        Problem::OtherMedia(loaded) => tf(
            "{host} now has {tape} loaded",
            &[("host", &host), ("tape", loaded)],
        ),
        Problem::NoHighResolution => tf(
            "{host} doesn't print in high resolution",
            &[("host", &host)],
        ),
        Problem::DoesNotFit(error) => error.to_string(),
    }
}

/// How a job ended, in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Printed, on the printer with this name.
    Printed(String),
    /// Nothing went out (offline, an error, other tape): another printer may take it.
    NotSent(String),
    /// Sent, and then it failed: maybe partly printed, so not sent again elsewhere.
    Failed(String),
}

/// A link to one printer.
pub struct Link {
    /// Its address.
    pub host: String,
    link: monitor::Link<()>,
}

impl Link {
    /// Starts asking `host`; `wake` is called when something changed (the GUI repaints).
    #[must_use]
    pub fn start(host: String, wake: impl Fn() + Send + 'static) -> Self {
        let link = monitor::Link::start(host.clone(), wake);
        Self { host, link }
    }

    /// The latest state.
    #[must_use]
    pub fn state(&self) -> State {
        self.link.state()
    }

    /// Queues labels (bitmaps) for `media`, as one job, printed as `options` say (drawn at
    /// their resolution).
    pub fn print(&self, labels: Vec<Bitmap>, media: &'static Media, options: JobOptions) {
        let job = Job {
            pages: labels,
            media,
            options,
            wider_tape: false,
        };
        self.link.print(job, ());
    }

    /// Whether its model prints in high resolution (as far as known now).
    #[must_use]
    pub fn has_high_resolution(&self) -> bool {
        self.state()
            .status()
            .is_some_and(PrinterStatus::high_resolution)
    }

    /// How the jobs since the last call ended.
    pub fn results(&self) -> Vec<Outcome> {
        self.link
            .results()
            .into_iter()
            .map(|((), outcome)| match outcome {
                monitor::Outcome::Printed(name) => Outcome::Printed(name),
                monitor::Outcome::NotSent(problem) => {
                    Outcome::NotSent(problem_text(&self.host, &problem))
                }
                monitor::Outcome::Failed(error) => Outcome::Failed(error),
            })
            .collect()
    }
}
