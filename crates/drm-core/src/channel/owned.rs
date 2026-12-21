//! Owning wrapper over an attached endpoint so runtime capabilities (`drm-rpc`,
//! the C ABI service surface) can own a topic without self-referential borrows.
//! REQ: REQ-CORE-102, REQ-CORE-103, REQ-CORE-107.

use super::attached::AttachedChannel;
use super::lifecycle::{Consumer, Publisher};
use super::{ReadOutcome, ReaderState};
use drm_types::Status;

/// Owns either a publisher authority or a read-only consumer attachment and
/// derives a fresh [`AttachedChannel`] view per operation.
/// REQ: REQ-CORE-103.
pub enum OwnedAttachedTopic {
    /// Owned publisher endpoint (single writer authority).
    Publisher {
        /// Validated publisher lifecycle handle.
        endpoint: Publisher,
        /// Deployment payload-slot alignment.
        slot_align: u64,
    },
    /// Owned consumer endpoint.
    Consumer {
        /// Validated consumer lifecycle handle.
        endpoint: Consumer,
        /// Deployment payload-slot alignment.
        slot_align: u64,
    },
}

impl OwnedAttachedTopic {
    /// Wraps an owned publisher endpoint.
    /// REQ: REQ-CORE-102.
    #[must_use]
    pub fn publisher(endpoint: Publisher, slot_align: u64) -> Self {
        Self::Publisher {
            endpoint,
            slot_align,
        }
    }

    /// Wraps an owned consumer endpoint.
    /// REQ: REQ-CORE-103.
    #[must_use]
    pub fn consumer(endpoint: Consumer, slot_align: u64) -> Self {
        Self::Consumer {
            endpoint,
            slot_align,
        }
    }

    /// Builds a short-lived channel view over the owned mapping.
    /// REQ: REQ-CORE-103.
    ///
    /// # Errors
    /// Attachment validation/layout errors.
    pub fn channel(&self) -> Result<AttachedChannel<'_>, Status> {
        match self {
            Self::Publisher {
                endpoint,
                slot_align,
            } => AttachedChannel::new(endpoint.mapping(), &endpoint.view, *slot_align),
            Self::Consumer {
                endpoint,
                slot_align,
            } => AttachedChannel::new(endpoint.mapping(), &endpoint.view, *slot_align),
        }
    }

    /// Declared payload capacity in bytes.
    /// REQ: REQ-CORE-103.
    ///
    /// # Errors
    /// Attachment/layout errors.
    pub fn sample_max(&self) -> Result<u64, Status> {
        Ok(self.channel()?.sample_max())
    }

    /// Current publisher epoch.
    /// REQ: REQ-CORE-106.
    ///
    /// # Errors
    /// Attachment/layout errors.
    pub fn epoch(&self) -> Result<u32, Status> {
        Ok(self.channel()?.epoch())
    }

    /// Fresh reader cursor.
    /// REQ: REQ-CORE-103.
    ///
    /// # Errors
    /// Attachment/layout errors.
    pub fn reader(&self) -> Result<ReaderState, Status> {
        Ok(self.channel()?.reader())
    }

    /// Copy-publishes a sample.
    /// REQ: REQ-CORE-102.
    ///
    /// # Errors
    /// Attachment, busy, or overflow status.
    pub fn publish(&self, src: &[u8]) -> Result<u64, Status> {
        self.channel()?.publish(src)
    }

    /// Copy-reads the next sample after the cursor.
    /// REQ: REQ-CORE-103.
    ///
    /// # Errors
    /// Attachment or read status.
    pub fn read_next(
        &self,
        state: &mut ReaderState,
        dst: &mut [u8],
    ) -> Result<ReadOutcome, Status> {
        self.channel()?.read_next(state, dst)
    }
}
