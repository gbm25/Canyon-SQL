//! Prints Canyon's `warn` and `error` events (or, with `init_info`, `info` too) to
//! stderr, `WARN <message> <fields>`, so a test can read them. Only what's logged after
//! `init` shows up.

use std::fmt::{self, Write as _};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

pub fn init() {
    // A second `init` keeps the first subscriber
    let _ = tracing::subscriber::set_global_default(Stderr(Level::WARN));
}

/// [`init`], with `info` events too.
#[allow(dead_code)]
pub fn init_info() {
    let _ = tracing::subscriber::set_global_default(Stderr(Level::INFO));
}

/// The most verbose level printed.
struct Stderr(Level);

struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, " {value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

impl Subscriber for Stderr {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.0
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut line = Line(event.metadata().level().to_string());
        event.record(&mut line);
        eprintln!("{}", line.0);
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}
