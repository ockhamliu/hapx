// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The client half of the shared-host endpoint contract.
//!
//! A [`HostClient`] is a framed standard-LSP connection to a running
//! `hapx serve lsp-host`. It owns only the endpoint and the bounded frame
//! reader/writer; lifecycle, documents, project discovery and request state
//! stay in the host session. That split is what lets `hapx serve lsp --shared`
//! be a frame-faithful stdio bridge and what a later `hapx code` auto-reuse
//!  can build on without a second protocol adapter.
//!
//! Nothing here starts a host. A failed connect is returned to the caller,
//! which is the only layer that knows how to tell the user to start one.

use std::io::{BufReader, Write as _};

use anyhow::{Context as _, Result};
use lsp_server::Message;

use super::{
    endpoint::{Endpoint, HostOs},
    transport::HostStream,
};

/// One framed connection to a shared `lsp-host`.
pub(crate) struct HostClient {
    reader: BufReader<HostStream>,
    writer: HostStream,
}

/// The read half of a split [`HostClient`].
pub(crate) struct HostReader {
    reader: BufReader<HostStream>,
}

/// The write half of a split [`HostClient`].
pub(crate) struct HostWriter {
    stream: HostStream,
}

impl HostClient {
    /// Connect to `endpoint`; the caller reports the failure and never starts a
    /// host on this command's behalf.
    pub(crate) fn connect(endpoint: &Endpoint) -> Result<Self> {
        // Re-check the platform rules a caller could have bypassed by
        // constructing the endpoint directly, mirroring `HostServer::start`.
        endpoint.ensure_supported(HostOs::current())?;
        let stream = HostStream::connect(endpoint)
            .with_context(|| format!("cannot connect to {}", endpoint.display()))?;
        stream
            .set_nonblocking(false)
            .context("cannot make the lsp-host client stream blocking")?;
        let writer = stream
            .try_clone()
            .context("cannot clone the lsp-host client stream")?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
        })
    }

    /// Split the connection into its read and write halves so a bridge can pump
    /// the two directions on separate threads without duplicating framing.
    pub(crate) fn into_split(self) -> (HostReader, HostWriter) {
        (
            HostReader {
                reader: self.reader,
            },
            HostWriter {
                stream: self.writer,
            },
        )
    }
}

impl HostReader {
    /// Read one framed message; `Ok(None)` is the host closing the connection.
    pub(crate) fn recv(&mut self) -> std::io::Result<Option<Message>> {
        arkts_lsp::server::read_message(&mut self.reader)
    }
}

impl HostWriter {
    /// Write one framed message and flush it; a slow host therefore applies
    /// backpressure to the caller instead of growing an unbounded queue.
    pub(crate) fn send(&mut self, message: &Message) -> std::io::Result<()> {
        message.write(&mut self.stream)?;
        self.stream.flush()
    }

    /// Close this connection. Only this session ends; the host and every other
    /// connection keep running.
    pub(crate) fn shutdown(&self) -> std::io::Result<()> {
        self.stream.shutdown()
    }
}
