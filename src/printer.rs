//! One printer, on the network or on USB (`usb:<serial>`): its status every few seconds, and
//! print jobs, on a thread of its own. A Brother QL, or a Zebra on USB ([`Status`]): a Zebra
//! doesn't say which labels it has, they are set per printer
//! ([`Settings::zebra_media`]).
//!
//! Around a print no link asks for a status: every request over USB keeps the printer with
//! USB until USB is quiet for a few seconds, and meanwhile network jobs wait in it (one
//! printer can be set on the network and on USB). So a job stops the polling of every link
//! and goes out at once; the polling stays held until it has printed. The network doesn't
//! tell when: the time the printer may still be with USB ([`USB_RELEASE`]) and the tape
//! takes, then until the printer is ready again ([`NOT_READY_MAX`] at most).
//!
//! A USB printer is first looked for among the devices Windows has plugged in
//! ([`usb::is_present`], no request to the printer): unplugged is offline at once, whatever
//! the network says.
//!
//! A USB printer that also answers on the network (the same serial) isn't asked over USB at
//! all: its status is the network's (SNMP, from the network card: it doesn't hold the
//! printer). Only a job on its USB link reads the status there, right before.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::tf;
use crate::settings::Settings;
use ql_raster::label::Bitmap;
use ql_raster::zebra::{self, HostStatus};
use ql_raster::{Brand, Media, PrinterError, job, net, raster, usb};

/// How often the status is asked.
const POLL: Duration = Duration::from_secs(3);

/// How long the printer stays with USB after the last request there (measured on the QL-710W:
/// within 6 s; a little more).
const USB_RELEASE: Duration = Duration::from_secs(7);

/// Polling held at most this long for one job (if something goes wrong on the way).
const JOB_HOLD_MAX: Duration = Duration::from_secs(180);

/// After a job, how long to wait at most for the printer to report ready.
const NOT_READY_MAX: Duration = Duration::from_secs(30);

/// Tape speed taken for a print time: slower than the QL's 150 mm/s at its fastest (HQ,
/// cooling, the cut), so the estimate errs long.
const MM_PER_SECOND: f32 = 50.0;

/// The polling of every link: held while a job prints, and when USB was last asked.
struct Polling {
    held_until: Option<Instant>,
    last_usb: Option<Instant>,
}

static POLLING: Mutex<Polling> = Mutex::new(Polling {
    held_until: None,
    last_usb: None,
});

fn polling<T>(change: impl FnOnce(&mut Polling) -> T) -> Option<T> {
    POLLING.lock().ok().map(|mut polling| change(&mut polling))
}

/// Until when the polling is held, if it is.
fn held_until() -> Option<Instant> {
    polling(|polling| polling.held_until)
        .flatten()
        .filter(|until| *until > Instant::now())
}

/// How long the printer may still be with USB (asked there less than `USB_RELEASE` ago): a
/// network job waits in it that long.
fn usb_release() -> Duration {
    polling(|polling| polling.last_usb)
        .flatten()
        .map_or(Duration::ZERO, |last| {
            (last + USB_RELEASE).saturating_duration_since(Instant::now())
        })
}

/// About how long `pages` take to print (lines of `resolution`), cut and fed.
fn print_time(
    pages: &[Vec<[u8; raster::BYTES_PER_LINE]>],
    resolution: job::Resolution,
) -> Duration {
    let lines_per_mm = match resolution {
        job::Resolution::Normal => 300.0 / 25.4,
        job::Resolution::High => 600.0 / 25.4,
    };
    let lines: usize = pages.iter().map(Vec::len).sum();
    Duration::from_secs_f32(2.0 + pages.len() as f32 + lines as f32 / lines_per_mm / MM_PER_SECOND)
}

/// What a printer says about itself.
#[derive(Debug, Clone)]
pub enum Status {
    /// A Brother QL's status: model, errors, the tape loaded.
    Brother(ql_raster::Status),
    /// A Zebra's host status: problems, labels waiting, the label length it measured.
    Zebra(HostStatus),
}

impl Status {
    /// Whether it can print now.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        match self {
            Self::Brother(status) => status.is_ready(),
            Self::Zebra(status) => status.problems().is_empty(),
        }
    }

    /// What keeps it from printing.
    #[must_use]
    pub fn problems(&self) -> Vec<&'static str> {
        match self {
            Self::Brother(status) => status.error_names(),
            Self::Zebra(status) => status.problems(),
        }
    }

    /// Its model: `Brother QL-710W`, or `Zebra`.
    #[must_use]
    pub fn model(&self) -> String {
        match self {
            Self::Brother(status) => format!("Brother {}", status.model),
            Self::Zebra(_) => "Zebra".to_owned(),
        }
    }

    /// Whether it prints 600 dpi along the tape (a Brother model that has it).
    #[must_use]
    pub fn high_resolution(&self) -> bool {
        matches!(self, Self::Brother(status) if status.model.high_resolution())
    }

    /// The tape or labels loaded: a Brother's as it reports, a Zebra's as set for `host`.
    #[must_use]
    pub fn media(&self, settings: &Settings, host: &str) -> Option<&'static Media> {
        match self {
            Self::Brother(status) => status.loaded_media(),
            Self::Zebra(status) => Some(settings.zebra_media(host, status.label_length)),
        }
    }

    /// Whether it has `media` loaded (a Zebra: any of its labels, it can't tell).
    #[must_use]
    pub fn has_media(&self, media: &Media) -> bool {
        match self {
            Self::Brother(status) => media.brand == Brand::Brother && status.has_media(media),
            Self::Zebra(_) => media.brand == Brand::Zebra,
        }
    }

    /// The tape loaded, in words; a Zebra's as set for `host`.
    #[must_use]
    pub fn media_description(&self, settings: &Settings, host: &str) -> String {
        match self {
            Self::Brother(status) => status.media_description(),
            Self::Zebra(_) => self
                .media(settings, host)
                .map(ToString::to_string)
                .unwrap_or_default(),
        }
    }
}

/// The status of the USB printer at `address`, as its brand says it.
pub fn query_usb(address: &str) -> Result<Status, PrinterError> {
    match usb::brand(address) {
        Some(Brand::Zebra) => usb::zebra_status(address).map(Status::Zebra),
        _ => usb::query_status(address).map(Status::Brother),
    }
}

/// What is known about a printer.
#[derive(Debug, Clone)]
pub enum State {
    /// Not asked yet.
    Checking,
    /// It answered.
    Online {
        /// Its status (tape, errors).
        status: Status,
        /// Its model (`Brother QL-710W`, `Zebra`), when it says.
        model: Option<String>,
        /// Its own name (SNMP `sysName`), when it has one.
        name: Option<String>,
    },
    /// It didn't answer.
    Offline,
}

impl State {
    /// The tape loaded, when the printer at `host` is ready to print.
    #[must_use]
    pub fn ready_media(&self, settings: &Settings, host: &str) -> Option<&'static Media> {
        match self {
            Self::Online { status, .. } if status.is_ready() => status.media(settings, host),
            _ => None,
        }
    }
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Printed, on the printer with this name.
    Printed(String),
    /// Nothing went out (offline, an error, other tape): another printer may take it.
    NotSent(String),
    /// Sent, and then it failed: maybe partly printed, so not sent again elsewhere.
    Failed(String),
}

/// Labels (raster bitmaps) for a medium, cut and at a resolution: one job.
type Job = (Vec<Bitmap>, &'static Media, job::Cut, job::Resolution);

/// A link to one printer.
pub struct Link {
    /// Its address.
    pub host: String,
    state: Arc<Mutex<State>>,
    jobs: Sender<Job>,
    results: Receiver<Outcome>,
}

impl Link {
    /// Starts asking `host`; `wake` is called when something changed (the GUI repaints).
    #[must_use]
    pub fn start(host: String, wake: impl Fn() + Send + 'static) -> Self {
        let state = Arc::new(Mutex::new(State::Checking));
        let (jobs, job_receiver) = mpsc::channel();
        let (result_sender, results) = mpsc::channel();
        let (worker_host, worker_state) = (host.clone(), Arc::clone(&state));
        std::thread::spawn(move || {
            worker(
                &worker_host,
                &worker_state,
                &job_receiver,
                &result_sender,
                &wake,
            );
        });
        Self {
            host,
            state,
            jobs,
            results,
        }
    }

    /// The latest state.
    #[must_use]
    pub fn state(&self) -> State {
        self.state
            .lock()
            .map(|state| state.clone())
            .unwrap_or(State::Checking)
    }

    /// Queues labels (raster bitmaps) for `media`, as one job, cut as `cut` says, drawn at
    /// `resolution`.
    pub fn print(
        &self,
        labels: Vec<Bitmap>,
        media: &'static Media,
        cut: job::Cut,
        resolution: job::Resolution,
    ) {
        let _ = self.jobs.send((labels, media, cut, resolution));
    }

    /// Whether its model prints in high resolution (as far as known now).
    #[must_use]
    pub fn has_high_resolution(&self) -> bool {
        matches!(self.state(), State::Online { status, .. } if status.high_resolution())
    }

    /// How the jobs since the last call ended.
    pub fn results(&self) -> Vec<Outcome> {
        self.results.try_iter().collect()
    }
}

/// The network printers that answer: address, serial and latest status.
static ON_THE_NETWORK: Mutex<Vec<(String, String, ql_raster::Status)>> = Mutex::new(Vec::new());

/// The latest network status of USB printer `address`, when it answers on the network too.
#[must_use]
pub fn network_status(address: &str) -> Option<ql_raster::Status> {
    ON_THE_NETWORK
        .lock()
        .ok()?
        .iter()
        .find_map(|(_, serial, status)| usb::has_serial(address, serial).then(|| status.clone()))
}

/// Notes network printer `host`'s status (`None`: it doesn't answer); its serial is asked once.
fn note_network(host: &str, status: Option<&ql_raster::Status>) {
    let Ok(mut known) = ON_THE_NETWORK.lock() else {
        return;
    };
    let serial = known
        .iter()
        .find(|(known, ..)| known == host)
        .map(|(_, serial, _)| serial.clone());
    known.retain(|(known, ..)| known != host);
    let Some(status) = status else {
        return;
    };
    drop(known);
    let serial = serial.or_else(|| net::query_serial(host).ok().flatten());
    if let (Some(serial), Ok(mut known)) = (serial, ON_THE_NETWORK.lock()) {
        known.push((host.to_owned(), serial, status.clone()));
    }
}

/// The state for polling: a USB printer that answers on the network from there.
fn poll_state(host: &str) -> State {
    if usb::is_usb(host) && !usb::is_present(host) {
        return State::Offline;
    }
    if usb::is_usb(host)
        && let Some(status) = network_status(host)
    {
        return State::Online {
            model: Some(format!("Brother {}", status.model)),
            name: Some("USB".to_owned()),
            status: Status::Brother(status),
        };
    }
    read_state(host)
}

/// The state, asked of the printer itself.
fn read_state(host: &str) -> State {
    if usb::is_usb(host) {
        let state = read_usb_state(host);
        polling(|polling| polling.last_usb = Some(Instant::now()));
        return state;
    }
    match net::query_status(host) {
        Ok(status) => {
            note_network(host, Some(&status));
            State::Online {
                status: Status::Brother(status),
                model: net::query_model_name(host).ok(),
                name: net::query_name(host).ok().flatten(),
            }
        }
        Err(_) => {
            note_network(host, None);
            State::Offline
        }
    }
}

/// On USB the status is all there is: the model from it, "USB" as its name.
fn read_usb_state(host: &str) -> State {
    if !usb::is_present(host) {
        return State::Offline;
    }
    match query_usb(host) {
        Ok(status) => State::Online {
            model: Some(status.model()),
            name: Some("USB".to_owned()),
            status,
        },
        Err(_) => State::Offline,
    }
}

fn worker(
    host: &str,
    state: &Mutex<State>,
    jobs: &Receiver<Job>,
    results: &Sender<Outcome>,
    wake: &dyn Fn(),
) {
    let publish = |new: State| {
        if let Ok(mut current) = state.lock() {
            *current = new;
        }
        wake();
    };
    let mut next_poll = Instant::now();
    // After this link's job: until when to wait for the printer to be ready again.
    let mut ready_by: Option<Instant> = None;

    loop {
        // Held: look again shortly (the hold ends when the jobs have printed). This link's
        // jobs: then until the printer is ready, holding the others a little longer each time.
        let wait = if held_until().is_some() {
            Duration::from_millis(500)
        } else if let Some(deadline) = ready_by {
            let now = poll_state(host);
            let ready = matches!(&now, State::Online { status, .. } if status.is_ready());
            publish(now);
            if ready || Instant::now() > deadline {
                ready_by = None;
                polling(|polling| polling.held_until = None);
            } else {
                polling(|polling| polling.held_until = Some(Instant::now() + POLL));
            }
            next_poll = Instant::now() + POLL;
            Duration::from_millis(500)
        } else {
            if Instant::now() >= next_poll {
                publish(poll_state(host));
                next_poll = Instant::now() + POLL;
            }
            next_poll.saturating_duration_since(Instant::now())
        };
        let (labels, media, cut, resolution) = match jobs.recv_timeout(wait) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };

        // No link asks anything until this job has printed (after the ones before it).
        let before = held_until();
        polling(|polling| polling.held_until = Some(Instant::now() + JOB_HOLD_MAX));
        let on_usb = usb::is_usb(host);
        // The tape right before printing, not from a status seconds ago.
        let fresh = read_state(host);
        let sent = match &fresh {
            State::Online { status, .. }
                if status.has_media(media) && status.is_ready() && media.brand == Brand::Zebra =>
            {
                // Over USB it returns once printed; on the network it isn't polled (no status).
                let bytes = zebra::pages_bytes(&labels, &zebra::Settings::default());
                if on_usb {
                    usb::send_job(host, &bytes)
                } else {
                    net::send_job(host, &bytes)
                }
                .map(|()| Duration::ZERO)
                .map_err(|error| Outcome::Failed(error.to_string()))
            }
            State::Online {
                status: Status::Brother(status),
                ..
            } if status.has_media(media) && status.is_ready() => {
                labels
                    .iter()
                    .map(|bitmap| raster::raster_lines_at(bitmap, media, resolution))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| error.to_string())
                    .map_err(Outcome::NotSent)
                    .and_then(|pages| {
                        let page_refs: Vec<&[_]> = pages.iter().map(Vec::as_slice).collect();
                        // TIFF on models that take it: a fraction of the data.
                        let compression = if status.model.compression() {
                            job::Compression::Tiff
                        } else {
                            job::Compression::None
                        };
                        let bytes =
                            job::pages_bytes(&page_refs, media, cut, resolution, compression);
                        // Over USB the printer says when it's done; the network doesn't.
                        if on_usb {
                            usb::send_job(host, &bytes).map(|()| Duration::ZERO)
                        } else {
                            net::send_job(host, &bytes)
                                .map(|()| usb_release() + print_time(&pages, resolution))
                        }
                        .map_err(|error| Outcome::Failed(error.to_string()))
                    })
            }
            State::Online { status, .. } if !status.is_ready() => Err(Outcome::NotSent(tf(
                "{host} reports {errors}",
                &[("host", &host), ("errors", &status.problems().join(", "))],
            ))),
            State::Online { status, .. } => Err(Outcome::NotSent(tf(
                "{host} now has {tape} loaded",
                &[
                    ("host", &host),
                    ("tape", &status.media_description(&Settings::load(), host)),
                ],
            ))),
            _ => Err(Outcome::NotSent(tf(
                "{host} doesn't answer",
                &[("host", &host)],
            ))),
        };
        let outcome = match &sent {
            Ok(_) => Outcome::Printed(match &fresh {
                State::Online { name, model, .. } => name
                    .clone()
                    .or_else(|| model.clone())
                    .unwrap_or_else(|| host.to_owned()),
                _ => host.to_owned(),
            }),
            Err(outcome) => outcome.clone(),
        };
        publish(fresh);
        let _ = results.send(outcome);
        wake();

        // Printed: hold the polling for the time it takes (after what still prints), then
        // look whether the printer is ready. Not sent: as it was.
        let until = match sent {
            Ok(printing) => {
                let printed = before.unwrap_or_else(Instant::now).max(Instant::now()) + printing;
                ready_by = Some(printed + NOT_READY_MAX);
                Some(printed)
            }
            Err(_) => before,
        };
        polling(|polling| polling.held_until = until);
        next_poll = Instant::now() + POLL;
    }
}
