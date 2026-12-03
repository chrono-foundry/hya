//! Typed payloads and dispatch shared by host and bundle transports.

use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroU64;

use prost::Message;
use serde::{Serialize, de::DeserializeOwned};

use crate::{ffi, wire::AttachmentRef};

/// A generated protobuf message with its canonical protojson codec.
pub trait WireMessage: Message + Default + Serialize + DeserializeOwned {}

impl<T: Message + Default + Serialize + DeserializeOwned> WireMessage for T {}

/// A non-OK terminal status, with optional detail in the call encoding.
#[derive(Debug, thiserror::Error)]
#[error("native status {code}: {message}")]
pub struct CallError {
    /// C ABI status code.
    pub code: ffi::StatusCode,
    /// UTF-8 diagnostic.
    pub message: String,
    /// Encoded error detail.
    pub detail: Vec<u8>,
}

impl From<ffi::StatusCode> for CallError {
    fn from(code: ffi::StatusCode) -> Self {
        Self {
            code,
            message: String::new(),
            detail: Vec::new(),
        }
    }
}

/// A message and its ordered, record-local out-of-band attachments.
#[derive(Debug)]
pub struct Packet<M, A> {
    /// Typed or encoded message.
    pub message: M,
    /// Contents selected by the message's attachment references.
    pub attachments: Vec<A>,
}

/// A protobuf or protojson packet.
pub type Encoded<A> = Packet<Vec<u8>, A>;

impl<M: Default, A> Default for Packet<M, A> {
    fn default() -> Self {
        Self::new(M::default())
    }
}

impl<M, A> Packet<M, A> {
    /// Create a packet with no attachments.
    pub fn new(message: M) -> Self {
        Self {
            message,
            attachments: Vec::new(),
        }
    }

    /// Append an attachment and return its zero-based wire reference.
    pub fn attach(&mut self, attachment: A) -> Result<AttachmentRef, CallError> {
        let index =
            u32::try_from(self.attachments.len()).map_err(|_| ffi::STATUS_RESOURCE_EXHAUSTED)?;
        self.attachments.push(attachment);
        Ok(AttachmentRef { index })
    }

    /// Resolve a present reference, checking it against this packet's table.
    pub fn attachment(&self, reference: &AttachmentRef) -> Result<&A, CallError> {
        self.attachments
            .get(reference.index as usize)
            .ok_or_else(|| ffi::STATUS_INVALID_ARGUMENT.into())
    }
}

impl<M: WireMessage, A> Packet<M, A> {
    /// Encode only the message and preserve attachment order and ownership.
    pub fn encode(self, encoding: u32) -> Result<Encoded<A>, CallError> {
        let message = match encoding {
            ffi::ENCODING_PROTOBUF => self.message.encode_to_vec(),
            ffi::ENCODING_PROTOJSON => {
                serde_json::to_vec(&self.message).map_err(|err| CallError {
                    code: ffi::STATUS_INTERNAL,
                    message: err.to_string(),
                    detail: Vec::new(),
                })?
            }
            _ => return Err(ffi::STATUS_INVALID_ARGUMENT.into()),
        };
        Ok(Packet {
            message,
            attachments: self.attachments,
        })
    }
}

impl<A> Encoded<A> {
    /// Decode only the message. Unknown protojson keys are ignored.
    pub fn decode<M: WireMessage>(self, encoding: u32) -> Result<Packet<M, A>, CallError> {
        let message = decode_message(&self.message, encoding)?;
        Ok(Packet {
            message,
            attachments: self.attachments,
        })
    }
}

/// Decode a message directly from borrowed bytes, such as a conduit slab.
pub fn decode_message<M: WireMessage>(bytes: &[u8], encoding: u32) -> Result<M, CallError> {
    match encoding {
        ffi::ENCODING_PROTOBUF => M::decode(bytes).map_err(|err| err.to_string()),
        ffi::ENCODING_PROTOJSON => serde_json::from_slice(bytes).map_err(|err| err.to_string()),
        _ => return Err(ffi::STATUS_INVALID_ARGUMENT.into()),
    }
    .map_err(|message| CallError {
        code: ffi::STATUS_INVALID_ARGUMENT,
        message,
        detail: Vec::new(),
    })
}

/// A frame batch and its charge against the existing C transport's credit counter.
#[derive(Debug)]
pub struct FrameBatch<M, A> {
    /// Positive number of items in the batch.
    pub items: NonZeroU64,
    /// Batch message and its own attachment table.
    pub packet: Packet<M, A>,
}

impl<M: WireMessage, A> FrameBatch<M, A> {
    /// Encode a batch before handing it to the transport's credited sender.
    pub fn encode(self, encoding: u32) -> Result<FrameBatch<Vec<u8>, A>, CallError> {
        Ok(FrameBatch {
            items: self.items,
            packet: self.packet.encode(encoding)?,
        })
    }
}

impl<A> FrameBatch<Vec<u8>, A> {
    /// Decode a transport batch. Credit accounting stays in the transport.
    pub fn decode<M: WireMessage>(self, encoding: u32) -> Result<FrameBatch<M, A>, CallError> {
        Ok(FrameBatch {
            items: self.items,
            packet: self.packet.decode(encoding)?,
        })
    }
}

/// Stable wire method address and revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MethodId {
    /// Interface ID.
    pub interface: u32,
    /// Method ID local to that interface.
    pub method: u32,
    /// First revision implementing the method.
    pub since: u32,
}

/// Generated typed caller for one method, independent of FFI lifetimes.
#[derive(Clone, Copy, Debug)]
pub struct Method<I, O> {
    /// Stable method address.
    pub id: MethodId,
    types: PhantomData<fn(I) -> O>,
}

impl<I: WireMessage, O: WireMessage> Method<I, O> {
    pub(crate) const fn new(interface: u32, method: u32, since: u32) -> Self {
        Self {
            id: MethodId {
                interface,
                method,
                since,
            },
            types: PhantomData,
        }
    }

    /// Encode the request, invoke the wire transport and decode its OK reply.
    /// A transport error or an old peer's UNIMPLEMENTED passes through unchanged.
    pub async fn call<A, F>(
        &self,
        encoding: u32,
        request: Packet<I, A>,
        invoke: impl FnOnce(MethodId, Encoded<A>) -> F,
    ) -> Result<Packet<O, A>, CallError>
    where
        F: Future<Output = Result<Encoded<A>, CallError>>,
    {
        invoke(self.id, request.encode(encoding)?)
            .await?
            .decode(encoding)
    }
}

macro_rules! service {
    ($module:ident = ($interface:literal, $revision:literal);
        $($constant:ident : $method:ident($input:path) -> $output:path = ($id:literal, $since:literal);)*
    ) => {
        #[doc = concat!("Typed callers and dispatcher for ", stringify!($module), ".")]
        pub mod $module {
            use crate::ffi::STATUS_UNIMPLEMENTED;
            use crate::rpc::{CallError, Encoded, Method, Packet};

            /// Stable wire interface ID.
            pub const ID: u32 = $interface;
            /// Current interface revision.
            pub const REVISION: u32 = $revision;

            $(
                #[doc = concat!("Typed caller for ", stringify!($method), ".")]
                pub const $constant: Method<$input, $output> = Method::new(ID, $id, $since);
            )*

            /// Implement the methods offered by this peer.
            pub trait Handler<C, A>: Sync {
                $(
                    #[doc = concat!("Handle ", stringify!($method), ".")]
                    fn $method<'a>(
                        &'a self,
                        _context: &'a C,
                        _request: Packet<$input, A>,
                    ) -> impl std::future::Future<Output = Result<Packet<$output, A>, CallError>> + Send + 'a
                    {
                        async { Err(STATUS_UNIMPLEMENTED.into()) }
                    }
                )*
            }

            /// Dispatch a request routed to this interface. Revision is the
            /// revision served by this peer after negotiation.
            pub async fn dispatch<C, A>(
                handler: &impl Handler<C, A>,
                context: &C,
                revision: u32,
                method: u32,
                encoding: u32,
                request: Encoded<A>,
            ) -> Result<Encoded<A>, CallError> {
                match method {
                    $(
                        $id if revision >= $since => {
                            let request = request.decode(encoding)?;
                            handler.$method(context, request).await?.encode(encoding)
                        }
                    )*
                    _ => Err(STATUS_UNIMPLEMENTED.into()),
                }
            }
        }
    };
}

pub(crate) use service;
