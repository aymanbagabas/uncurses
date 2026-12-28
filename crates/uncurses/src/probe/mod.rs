//! The shared contract for capability queries and their reply records.
//!
//! A [`Probe`] writes a set of queries through any output writer and returns
//! a [`Record`] for their replies. The application passes events from its
//! input loop to [`Record::record`]. Probes from different crates share one
//! batch: each probe writes its queries, and the last probe in the batch
//! appends the Primary DA request selected by [`Terminator::PrimaryDa`].
//! Terminals answer queries in order, so the DA1 reply marks the end of the
//! batch.
//!
//! [`program::Probe`](crate::program::Probe) selects the core session queries
//! and returns a [`program::Capabilities`](crate::program::Capabilities)
//! record. [`Program::query_capabilities`](crate::program::Program::query_capabilities)
//! writes one probe's batch, flushes it, and collects its replies until DA1 or
//! a timeout. An application that combines probes defines its own probe and
//! record types: the probe calls each part in order, and the record routes
//! each event to the matching part.

use std::io::{self, Write};

use crate::event::Event;

/// Select the end of a probe's batch.
///
/// Pass [`PrimaryDa`](Self::PrimaryDa) to the last probe in a batch, and
/// [`Omit`](Self::Omit) to each earlier probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminator {
    /// Write only the probe's own queries. A later probe ends the batch.
    Omit,
    /// Append the Primary DA request (DA1,
    /// [`REQUEST_PRIMARY_DA`](crate::ansi::ctrl::REQUEST_PRIMARY_DA)) after
    /// the probe's queries.
    ///
    /// Terminals answer DA1 after the earlier queries, so its reply marks
    /// the end of the batch.
    PrimaryDa,
}

/// Write a set of terminal queries and return a record for their replies.
///
/// Implement this for a query set that an application or a companion crate
/// selects. [`program::Probe`](crate::program::Probe) is the core
/// implementation.
pub trait Probe {
    /// The record type that collects replies to this probe's queries.
    type Capabilities: Record;

    /// Write the selected queries to `writer` and return a record initialized
    /// for their replies.
    ///
    /// [`Terminator::PrimaryDa`] appends the Primary DA request after the
    /// queries. [`Terminator::Omit`] leaves the batch open for a later probe.
    /// The probe writes without a flush. The caller flushes the writer once,
    /// after the last probe in the batch.
    ///
    /// Errors propagate from the writer. An error can follow a partial write.
    fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: Terminator,
    ) -> io::Result<Self::Capabilities>;
}

/// Collect terminal replies from input events.
///
/// The application passes events from its own read loop, in arrival order.
/// Each record keeps the replies that it identifies and ignores other events.
/// [`Program::query_capabilities`](crate::program::Program::query_capabilities)
/// passes each event that it reads during its wait, including the DA1 reply.
pub trait Record {
    /// Update the record from `event`.
    ///
    /// The event is borrowed, so the caller can handle it after this call.
    fn record(&mut self, event: &Event);
}
