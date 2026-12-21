//! ROS 2 `tf2` interoperability adapter
//! ([ros2-integration-plan.md](../../../docs/spec/ros2-integration-plan.md) Phase 6).
//!
//! A thin adapter around [`QueryEngine`] — never a second transform engine:
//! `geometry_msgs/TransformStamped[]` (`tf2_msgs/TFMessage`) CDR payloads are
//! decoded with `drm-cdr`, permitted frame updates are applied to the declared
//! forest/edge set, and DRM Spatial results are exported as `TFMessage` CDR for
//! `/tf` and `/tf_static`. Frame ownership is explicit: an update for an
//! undeclared child, or one naming a different parent than declared, is
//! rejected (`UnauthorizedFrame` / `ConflictingParent`). Dynamic edges hold
//! single-writer authority (`EdgeAuthority`) when a lock directory is supplied.
//!
//! Timestamp meaning is preserved: every sample carries the source stamp as a
//! [`TimePoint`] on the configured ROS stamp clock identity plus the receive
//! [`TimePoint`]; no implicit clock comparison happens (I-S7).
//!
//! REQ: REQ-SPATIAL-010, REQ-SPATIAL-030, REQ-SPATIAL-035, REQ-SPATIAL-041.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use drm_cdr::{CdrError, CdrReader};

use crate::cache::EdgeSample;
use crate::clock::{ClockIdentity, TimePoint};
use crate::forest::SpaceForest;
use crate::query::QueryEngine;
use crate::transform::compose;
use crate::types::{SpatialError, Transform3};
use crate::writer::{EdgeAuthority, acquire as acquire_edge_authority};

/// TF adapter failure.
/// REQ: REQ-SPATIAL-010.
#[derive(Debug, Clone, PartialEq)]
pub enum TfError {
    /// Malformed CDR payload.
    Cdr(CdrError),
    /// Spatial layer error (writer conflict, invalid transform, …).
    Spatial(SpatialError),
    /// Frame update not permitted by the declared adapter rules.
    UnauthorizedFrame(String),
    /// Frame already owned by a different parent or edge.
    ConflictingParent {
        /// Child frame whose ownership conflicts.
        child: String,
        /// Declared parent.
        declared: String,
        /// Parent named by the update.
        requested: String,
    },
    /// Static frame was already published with a different transform.
    StaticConflict(String),
    /// Timestamp could not be represented (negative or overflow).
    InvalidStamp,
    /// Query had no resolvable transform.
    Unresolved(SpatialError),
}

impl From<CdrError> for TfError {
    fn from(e: CdrError) -> Self {
        Self::Cdr(e)
    }
}

impl From<SpatialError> for TfError {
    fn from(e: SpatialError) -> Self {
        Self::Spatial(e)
    }
}

impl fmt::Display for TfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cdr(e) => write!(f, "tf2: CDR error: {e}"),
            Self::Spatial(e) => write!(f, "tf2: spatial error: {e}"),
            Self::UnauthorizedFrame(frame) => write!(f, "tf2: unauthorized frame `{frame}`"),
            Self::ConflictingParent {
                child,
                declared,
                requested,
            } => write!(
                f,
                "tf2: frame `{child}` is declared under `{declared}`, update names `{requested}`"
            ),
            Self::StaticConflict(frame) => {
                write!(
                    f,
                    "tf2: static frame `{frame}` was updated with a different transform"
                )
            }
            Self::InvalidStamp => write!(f, "tf2: invalid timestamp"),
            Self::Unresolved(e) => write!(f, "tf2: query unresolved: {e}"),
        }
    }
}

impl std::error::Error for TfError {}

/// One decoded `geometry_msgs/TransformStamped`.
/// REQ: REQ-SPATIAL-035.
#[derive(Debug, Clone, PartialEq)]
pub struct TfTransform {
    /// Parent frame id (`header.frame_id`).
    pub parent: String,
    /// Child frame id (`child_frame_id`).
    pub child: String,
    /// Source stamp with its clock identity.
    pub stamp: TimePoint,
    /// Rigid transform parent → child.
    pub transform: Transform3,
}

/// Declared rule for one child frame.
#[derive(Debug, Clone, PartialEq)]
enum TfRule {
    Static {
        parent: String,
        transform: Transform3,
    },
    Dynamic {
        parent: String,
        edge: u32,
    },
}

/// TF ↔ DRM Spatial adapter around one [`QueryEngine`].
/// REQ: REQ-SPATIAL-010, REQ-SPATIAL-030.
pub struct TfAdapter {
    engine: QueryEngine,
    rules: BTreeMap<String, TfRule>,
    edges: BTreeMap<u32, String>,
    authorities: Vec<EdgeAuthority>,
    stamp_clock: ClockIdentity,
    receive_clock: ClockIdentity,
}

impl TfAdapter {
    /// Creates an adapter over `engine` with explicit stamp/receive clock
    /// identities (timestamps are never silently compared across domains).
    /// REQ: REQ-SPATIAL-004.
    #[must_use]
    pub fn new(
        engine: QueryEngine,
        stamp_clock: ClockIdentity,
        receive_clock: ClockIdentity,
    ) -> Self {
        Self {
            engine,
            rules: BTreeMap::new(),
            edges: BTreeMap::new(),
            authorities: Vec::new(),
            stamp_clock,
            receive_clock,
        }
    }

    /// The underlying query engine.
    /// REQ: REQ-SPATIAL-024.
    #[must_use]
    pub fn engine(&self) -> &QueryEngine {
        &self.engine
    }

    /// Mutable access to the underlying query engine.
    /// REQ: REQ-SPATIAL-024.
    #[must_use]
    pub fn engine_mut(&mut self) -> &mut QueryEngine {
        &mut self.engine
    }

    /// The stamp clock identity attached to decoded TF timestamps.
    /// REQ: REQ-SPATIAL-004.
    #[must_use]
    pub fn stamp_clock(&self) -> ClockIdentity {
        self.stamp_clock
    }

    /// Registers a permitted static frame (`/tf_static`) and adds it to the
    /// forest. Duplicate children or parent conflicts are refused.
    /// REQ: REQ-SPATIAL-010.
    ///
    /// # Errors
    /// [`TfError::ConflictingParent`] for a different existing parent;
    /// [`TfError::Spatial`] for a non-finite transform.
    pub fn register_static(
        &mut self,
        parent: &str,
        child: &str,
        transform: Transform3,
    ) -> Result<(), TfError> {
        if let Some(rule) = self.rules.get(child) {
            let existing_parent = match rule {
                TfRule::Static { parent, .. } | TfRule::Dynamic { parent, .. } => parent.as_str(),
            };
            if existing_parent != parent {
                return Err(TfError::ConflictingParent {
                    child: child.to_string(),
                    declared: existing_parent.to_string(),
                    requested: parent.to_string(),
                });
            }
            return Err(TfError::ConflictingParent {
                child: child.to_string(),
                declared: existing_parent.to_string(),
                requested: parent.to_string(),
            });
        }
        if !self.engine.forest().contains(parent) {
            self.engine.forest_mut().add_root(parent.to_string());
        }
        self.engine
            .forest_mut()
            .add_static(child.to_string(), parent.to_string(), transform)?;
        self.rules.insert(
            child.to_string(),
            TfRule::Static {
                parent: parent.to_string(),
                transform,
            },
        );
        Ok(())
    }

    /// Registers a permitted dynamic frame and acquires single-writer authority
    /// for its edge when `lock_dir` is supplied.
    /// REQ: REQ-SPATIAL-030.
    ///
    /// # Errors
    /// [`TfError::ConflictingParent`] for a duplicate child or edge;
    /// [`TfError::Spatial`] for a writer conflict.
    pub fn register_dynamic(
        &mut self,
        parent: &str,
        child: &str,
        edge: u32,
        lock_dir: Option<&Path>,
        node: u64,
    ) -> Result<(), TfError> {
        if let Some(rule) = self.rules.get(child) {
            let declared = match rule {
                TfRule::Static { parent, .. } | TfRule::Dynamic { parent, .. } => parent.as_str(),
            };
            return Err(TfError::ConflictingParent {
                child: child.to_string(),
                declared: declared.to_string(),
                requested: parent.to_string(),
            });
        }
        if let Some(existing) = self.edges.get(&edge) {
            return Err(TfError::ConflictingParent {
                child: child.to_string(),
                declared: existing.clone(),
                requested: parent.to_string(),
            });
        }
        if let Some(dir) = lock_dir {
            let authority = acquire_edge_authority(dir, edge, node)?;
            self.authorities.push(authority);
        }
        if !self.engine.forest().contains(parent) {
            self.engine.forest_mut().add_root(parent.to_string());
        }
        self.engine
            .forest_mut()
            .add_dynamic(child.to_string(), parent.to_string(), edge);
        self.rules.insert(
            child.to_string(),
            TfRule::Dynamic {
                parent: parent.to_string(),
                edge,
            },
        );
        self.edges.insert(edge, child.to_string());
        Ok(())
    }

    /// Applies one `tf2_msgs/TFMessage` CDR payload received at `receive_ns` on
    /// the receive clock. Returns the accepted child frame names in order.
    /// REQ: REQ-SPATIAL-010, REQ-SPATIAL-030, REQ-SPATIAL-035.
    ///
    /// # Errors
    /// Malformed CDR, unauthorized/conflicting frames, invalid stamps, or
    /// spatial writer errors. The whole message is validated before any update
    /// is published, so a rejected message applies nothing.
    pub fn apply_tf_message(
        &mut self,
        payload: &[u8],
        receive_ns: u64,
    ) -> Result<Vec<String>, TfError> {
        let transforms = decode_tf_message(payload, self.stamp_clock)?;
        self.apply_transforms(&transforms, receive_ns)
    }

    /// Applies decoded transforms atomically after validation.
    /// REQ: REQ-SPATIAL-030, REQ-SPATIAL-035.
    ///
    /// # Errors
    /// As [`Self::apply_tf_message`].
    pub fn apply_transforms(
        &mut self,
        transforms: &[TfTransform],
        receive_ns: u64,
    ) -> Result<Vec<String>, TfError> {
        // Validate every update first (all-or-nothing).
        for tf in transforms {
            let Some(rule) = self.rules.get(&tf.child) else {
                return Err(TfError::UnauthorizedFrame(tf.child.clone()));
            };
            let declared = match rule {
                TfRule::Static { parent, .. } | TfRule::Dynamic { parent, .. } => parent,
            };
            if declared != &tf.parent {
                return Err(TfError::ConflictingParent {
                    child: tf.child.clone(),
                    declared: declared.clone(),
                    requested: tf.parent.clone(),
                });
            }
            if let TfRule::Static { transform, .. } = rule
                && *transform != tf.transform
            {
                return Err(TfError::StaticConflict(tf.child.clone()));
            }
        }
        let receive = TimePoint::new(receive_ns, self.receive_clock);
        let mut accepted = Vec::with_capacity(transforms.len());
        for tf in transforms {
            if let Some(TfRule::Dynamic { edge, .. }) = self.rules.get(&tf.child) {
                let edge = *edge;
                let sample = EdgeSample::new(tf.transform, tf.stamp, receive);
                self.engine.publish(edge, &sample)?;
            }
            accepted.push(tf.child.clone());
        }
        Ok(accepted)
    }

    /// Exports the latest transform between two registered frames as one
    /// [`TfTransform`] (for publishing on `/tf`).
    /// REQ: REQ-SPATIAL-024.
    ///
    /// # Errors
    /// [`TfError::Unresolved`] when no transform is available.
    pub fn export_latest(
        &mut self,
        target: &str,
        reference: &str,
        now_ns: u64,
    ) -> Result<TfTransform, TfError> {
        self.engine.set_now(now_ns);
        let result = self.engine.latest(target, reference);
        let Some(transform) = result.transform else {
            let err = match result.error {
                Some(crate::plan::TransformError::ClockUnresolved) => SpatialError::ClockUnresolved,
                Some(crate::plan::TransformError::OutOfHistory) => SpatialError::OutOfHistory,
                Some(crate::plan::TransformError::ConcurrentUpdate) => SpatialError::InvalidArg,
                Some(crate::plan::TransformError::PathNotFound) | None => {
                    SpatialError::PathNotFound
                }
            };
            return Err(TfError::Unresolved(err));
        };
        let stamp = result
            .sample_time
            .unwrap_or_else(|| TimePoint::new(now_ns, self.stamp_clock));
        Ok(TfTransform {
            parent: reference.to_string(),
            child: target.to_string(),
            stamp,
            transform,
        })
    }

    /// Static transforms declared in the adapter (for `/tf_static`).
    /// REQ: REQ-SPATIAL-048.
    #[must_use]
    pub fn static_transforms(&self) -> Vec<TfTransform> {
        self.rules
            .iter()
            .filter_map(|(child, rule)| match rule {
                TfRule::Static { parent, transform } => Some(TfTransform {
                    parent: parent.clone(),
                    child: child.clone(),
                    stamp: TimePoint::new(0, self.stamp_clock),
                    transform: *transform,
                }),
                TfRule::Dynamic { .. } => None,
            })
            .collect()
    }
}

/// Decodes a `tf2_msgs/TFMessage` CDR payload (sequence of
/// `geometry_msgs/TransformStamped`).
/// REQ: REQ-SPATIAL-035.
///
/// # Errors
/// [`TfError::Cdr`] for malformed payloads; [`TfError::InvalidStamp`] for a
/// negative or overflowing stamp; [`TfError::Spatial`] for an invalid transform.
pub fn decode_tf_message(
    payload: &[u8],
    clock: ClockIdentity,
) -> Result<Vec<TfTransform>, TfError> {
    let mut r = CdrReader::new(payload)?;
    let count = r.read_sequence_len()?;
    let mut out = Vec::new();
    out.try_reserve_exact(count)
        .map_err(|_| TfError::Cdr(CdrError::LengthOverflow))?;
    for _ in 0..count {
        let sec = r.read_i32()?;
        let nanosec = r.read_u32()?;
        if sec < 0 || nanosec >= 1_000_000_000 {
            return Err(TfError::InvalidStamp);
        }
        let sec_ns = u64::try_from(sec)
            .ok()
            .and_then(|s| s.checked_mul(1_000_000_000))
            .ok_or(TfError::InvalidStamp)?;
        let stamp_ns = sec_ns
            .checked_add(u64::from(nanosec))
            .ok_or(TfError::InvalidStamp)?;
        let parent = r.read_string()?.to_string();
        let child = r.read_string()?.to_string();
        let tx = r.read_f64()?;
        let ty = r.read_f64()?;
        let tz = r.read_f64()?;
        let qx = r.read_f64()?;
        let qy = r.read_f64()?;
        let qz = r.read_f64()?;
        let qw = r.read_f64()?;
        let transform = Transform3::new([tx, ty, tz], [qx, qy, qz, qw])?;
        out.push(TfTransform {
            parent,
            child,
            stamp: TimePoint::new(stamp_ns, clock),
            transform,
        });
    }
    if r.remaining() != 0 {
        return Err(TfError::Cdr(CdrError::TrailingBytes));
    }
    Ok(out)
}

/// Encodes `transforms` as a `tf2_msgs/TFMessage` `CDR_LE` payload (with the
/// 4-byte encapsulation header) for `/tf` or `/tf_static`.
/// REQ: REQ-SPATIAL-035.
///
/// # Errors
/// [`TfError::InvalidStamp`] when a stamp cannot be split into `i32` seconds +
/// `u32` nanoseconds.
#[allow(clippy::similar_names)]
pub fn encode_tf_message(transforms: &[TfTransform]) -> Result<Vec<u8>, TfError> {
    let mut out = vec![0_u8, 1, 0, 0];
    let align = |out: &mut Vec<u8>, a: usize| {
        while !(out.len() - 4).is_multiple_of(a) {
            out.push(0);
        }
    };
    let put_u32 = |out: &mut Vec<u8>, v: u32| {
        align(out, 4);
        out.extend_from_slice(&v.to_le_bytes());
    };
    let put_i32 = |out: &mut Vec<u8>, v: i32| {
        put_u32(out, v.cast_unsigned());
    };
    let put_f64 = |out: &mut Vec<u8>, v: f64| {
        align(out, 8);
        out.extend_from_slice(&v.to_le_bytes());
    };
    let put_string = |out: &mut Vec<u8>, s: &str| {
        put_u32(out, u32::try_from(s.len() + 1).unwrap_or(u32::MAX));
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    };
    let count = u32::try_from(transforms.len()).map_err(|_| TfError::InvalidStamp)?;
    put_u32(&mut out, count);
    for tf in transforms {
        let sec = tf.stamp.value_ns / 1_000_000_000;
        let nanosec = tf.stamp.value_ns % 1_000_000_000;
        let sec_i32 = i32::try_from(sec).map_err(|_| TfError::InvalidStamp)?;
        let nano_u32 = u32::try_from(nanosec).map_err(|_| TfError::InvalidStamp)?;
        put_i32(&mut out, sec_i32);
        put_u32(&mut out, nano_u32);
        put_string(&mut out, &tf.parent);
        put_string(&mut out, &tf.child);
        for v in tf.transform.translation {
            put_f64(&mut out, v);
        }
        for v in tf.transform.rotation {
            put_f64(&mut out, v);
        }
    }
    Ok(out)
}

/// Composes a chain of transforms parent→child pairs into one transform
/// (helper for tests and adapters; uses the same SE(3) compose as the engine).
/// REQ: REQ-SPATIAL-038.
#[must_use]
pub fn compose_chain(transforms: &[Transform3]) -> Transform3 {
    transforms
        .iter()
        .fold(Transform3::IDENTITY, |acc, t| compose(&acc, t))
}

/// Convenience constructor for an engine with an empty forest (used by
/// callers building TF rules from scratch).
/// REQ: REQ-SPATIAL-010.
#[must_use]
pub fn new_engine(edge_count: usize) -> QueryEngine {
    QueryEngine::new(SpaceForest::new(), edge_count)
}
