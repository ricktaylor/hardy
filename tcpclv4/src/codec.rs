use std::{io, str::Utf8Error};

use hardy_bpv7::eid::{self, NodeId};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::{
    bytes::{Buf as _, BufMut as _, Bytes, BytesMut},
    codec::{Decoder, Encoder, Framed},
};
use tracing::debug;

/// The TCPCLv4 message codec's failures: bytes that do not decode as the
/// RFC 9174 wire dialect, and the I/O errors of the framed stream.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// The message type octet is not one defined by RFC 9174 Section 4.6.
    #[error("invalid message type {0}")]
    InvalidMessageType(u8),

    /// The framed stream's underlying I/O failed.
    ///
    /// `From<Error>` for the session error reclassifies this as transport, not
    /// dialect.
    #[error(transparent)]
    Io(#[from] io::Error),

    /// A SESS_INIT node ID is not valid UTF-8.
    #[error("invalid Node Id string: {0}")]
    InvalidNodeIdUtf8(#[from] Utf8Error),

    /// A SESS_INIT node ID does not parse as a BPv7 EID.
    #[error("invalid Node Id: {0}")]
    InvalidNodeId(#[from] eid::Error),

    /// A session or transfer extension item claims more bytes than its list
    /// declares, or the declared list length leaves a residue too short for
    /// an item header.
    #[error("extension list length disagrees with its items")]
    InvalidExtensionLength,

    /// An XFER_SEGMENT declares a data length beyond the local segment MRU
    /// (RFC 9174 Section 4.6), or beyond what this target can address.
    #[error("data length {data_length} of an XFER_SEGMENT exceeds the segment MRU {segment_mru}")]
    SegmentTooLarge { data_length: u64, segment_mru: u64 },

    /// A SESS_INIT or a START XFER_SEGMENT declares an extension list longer
    /// than the local segment MRU, the bound this entity puts on a list (RFC
    /// 9174 sets none).
    #[error("extension list length {list_length} exceeds the segment MRU {segment_mru}")]
    ExtensionListTooLong { list_length: u64, segment_mru: u64 },

    /// A node ID to be encoded is longer than the 65535 octets its SESS_INIT
    /// length field holds (RFC 9174 Section 4.6).
    #[error("a node ID of {0} octets exceeds the width of its length field")]
    NodeIdTooLong(usize),

    /// An extension item value to be encoded is longer than the 65535 octets
    /// its length field holds (RFC 9174 Sections 4.8 and 5.2.5).
    #[error("an extension item of {0} octets exceeds the width of its length field")]
    ExtensionItemTooLong(usize),

    /// An extension list to be encoded is longer than the 4294967295 octets
    /// its length field holds (RFC 9174 Sections 4.6 and 5.2.2).
    #[error("an extension list of {0} octets exceeds the width of its length field")]
    ExtensionListOverflow(u64),
}

#[repr(u8)]
#[expect(
    clippy::upper_case_acronyms,
    non_camel_case_types,
    reason = "the variants are RFC 9174's message type names"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    XFER_SEGMENT = 1,
    XFER_ACK = 2,
    XFER_REFUSE = 3,
    KEEPALIVE = 4,
    SESS_TERM = 5,
    MSG_REJECT = 6,
    SESS_INIT = 7,
}

impl TryFrom<u8> for MessageType {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::XFER_SEGMENT),
            2 => Ok(Self::XFER_ACK),
            3 => Ok(Self::XFER_REFUSE),
            4 => Ok(Self::KEEPALIVE),
            5 => Ok(Self::SESS_TERM),
            6 => Ok(Self::MSG_REJECT),
            7 => Ok(Self::SESS_INIT),
            n => Err(Error::InvalidMessageType(n)),
        }
    }
}

// RFC 9174 Section 4.6: the SESS_INIT layout.

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SessionInitMessage {
    pub keepalive_interval: u16,
    pub segment_mru: u64,
    pub transfer_mru: u64,
    pub node_id: Option<NodeId>,
    pub session_extensions: Vec<ExtensionItem>,
}

impl SessionInitMessage {
    fn encode(self, dst: &mut BytesMut) -> Result<(), Error> {
        dst.put_u8(MessageType::SESS_INIT as u8);
        dst.put_u16(self.keepalive_interval);
        dst.put_u64(self.segment_mru);
        dst.put_u64(self.transfer_mru);
        if let Some(node_id) = &self.node_id {
            let node_id = node_id.to_string();
            dst.put_u16(
                u16::try_from(node_id.len()).map_err(|_| Error::NodeIdTooLong(node_id.len()))?,
            );
            dst.put(node_id.as_bytes());
        } else {
            dst.put_u16(0);
        }
        ExtensionItem::encode_list(self.session_extensions, dst)
    }

    fn decode(src: &mut BytesMut, local_segment_mru: u64) -> Result<Option<Message>, Error> {
        // Header 1, keepalive 2, segment MRU 8, transfer MRU 8, node ID length
        // 2.
        if src.len() < 21 {
            return Ok(None);
        }

        // The cursor is a `&[u8]`: it reslices as it is read, and `src` is
        // advanced only once a whole message has arrived.
        let mut cursor = &src[..];
        cursor.advance(1);

        let keepalive_interval = cursor.get_u16();
        let segment_mru = cursor.get_u64();
        let transfer_mru = cursor.get_u64();
        let node_id_length = usize::from(cursor.get_u16());
        let node_id = if node_id_length > 0 {
            if cursor.len() < node_id_length {
                return Ok(None);
            }
            let node_id = str::from_utf8(&cursor[..node_id_length])?.parse()?;
            cursor.advance(node_id_length);
            Some(node_id)
        } else {
            None
        };

        if cursor.len() < 4 {
            return Ok(None);
        }
        let list_length = cursor.get_u32();
        let list_start = src.len() - cursor.len();
        let Some(list_length) =
            ExtensionItem::check_list(&mut cursor, list_length, local_segment_mru)?
        else {
            return Ok(None);
        };

        let message = src.split_to(src.len() - cursor.len()).freeze();
        let list = message.slice(list_start..list_start + list_length);
        Ok(Some(Message::SessionInit(SessionInitMessage {
            keepalive_interval,
            segment_mru,
            transfer_mru,
            node_id,
            session_extensions: ExtensionItem::split_list(list),
        })))
    }
}

// RFC 9174 Sections 4.8 and 5.2.5: session and transfer extension items share
// one layout.

#[derive(Debug, PartialEq, Eq)]
pub struct ExtensionItem {
    pub item_flags: ExtensionItemFlags,
    pub item_type: u16,
    pub item_value: Bytes,
}

impl ExtensionItem {
    // RFC 9174 Sections 4.8 and 5.2.5: the flags, type and length fields an
    // item carries before its value.
    const HEADER_LENGTH: u16 = 5;

    /// Writes `items` as a length-prefixed list.
    ///
    /// RFC 9174 Sections 4.6 and 5.2.2: the length prefix counts the octets
    /// of the list, not its items. Both lengths are derived from
    /// `item_value`, so neither can disagree with what is written.
    fn encode_list(items: Vec<Self>, dst: &mut BytesMut) -> Result<(), Error> {
        let item_lengths = items
            .iter()
            .map(|item| {
                u16::try_from(item.item_value.len())
                    .map_err(|_| Error::ExtensionItemTooLong(item.item_value.len()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let list_length = item_lengths
            .iter()
            .map(|&item_length| u64::from(Self::HEADER_LENGTH) + u64::from(item_length))
            .sum::<u64>();
        let list_length =
            u32::try_from(list_length).map_err(|_| Error::ExtensionListOverflow(list_length))?;

        dst.put_u32(list_length);
        for (item, item_length) in items.into_iter().zip(item_lengths) {
            dst.put_u8(item.item_flags.into());
            dst.put_u16(item.item_type);
            dst.put_u16(item_length);
            dst.put(item.item_value);
        }
        Ok(())
    }

    /// Checks the items of the list of `list_length` octets at the front of
    /// `cursor` and advances past them, returning the octets they span.
    ///
    /// The span is `None` until the whole list is buffered. RFC 9174
    /// Sections 4.6 and 5.2.2: the list is parsed by remaining octets, not by
    /// count.
    fn check_list(
        cursor: &mut &[u8],
        list_length: u32,
        segment_mru: u64,
    ) -> Result<Option<usize>, Error> {
        // Local policy, not RFC 9174: the segment MRU bounds the list, which
        // is buffered whole before its message completes.
        let list_length = u64::from(list_length);
        if list_length > segment_mru {
            return Err(Error::ExtensionListTooLong {
                list_length,
                segment_mru,
            });
        }
        let list_length =
            usize::try_from(list_length).map_err(|_| Error::ExtensionListTooLong {
                list_length,
                segment_mru,
            })?;

        let header_length = usize::from(Self::HEADER_LENGTH);
        let mut remaining = list_length;
        while remaining > 0 {
            // A `remaining` shorter than an item header would be left in the
            // buffer and parsed as the next message.
            if remaining < header_length {
                return Err(Error::InvalidExtensionLength);
            }
            if cursor.len() < header_length {
                return Ok(None);
            }
            // Flags 1, type 2, then the length of the value.
            cursor.advance(3);
            let item_length = usize::from(cursor.get_u16());
            // The item is measured against the list before its value is read,
            // so an overrunning length fails here rather than leaving the
            // decoder waiting for octets the list cannot hold.
            remaining = remaining
                .checked_sub(header_length + item_length)
                .ok_or(Error::InvalidExtensionLength)?;

            if cursor.len() < item_length {
                return Ok(None);
            }
            cursor.advance(item_length);
        }
        Ok(Some(list_length))
    }

    /// Splits a list that [`Self::check_list`] accepted into its items, each
    /// value a slice of `list`.
    fn split_list(mut list: Bytes) -> Vec<Self> {
        let mut items = Vec::new();
        while !list.is_empty() {
            let item_flags = list.get_u8().into();
            let item_type = list.get_u16();
            let item_length = usize::from(list.get_u16());
            items.push(Self {
                item_flags,
                item_type,
                item_value: list.split_to(item_length),
            });
        }
        items
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionItemFlags {
    pub critical: bool,
    pub reserved: u8,
}

impl From<u8> for ExtensionItemFlags {
    fn from(value: u8) -> Self {
        let reserved = value & 0xFE;
        if reserved != 0 {
            debug!("Parsing an extension item with reserved flag bits set: {reserved:#x}");
        }
        Self {
            critical: value & 1 != 0,
            reserved,
        }
    }
}

impl From<ExtensionItemFlags> for u8 {
    fn from(value: ExtensionItemFlags) -> u8 {
        // RFC 9174 Sections 4.8 and 5.2.5: a sender sets the reserved bits to
        // 0, so the bits kept from the peer are not written back.
        u8::from(value.critical)
    }
}

// RFC 9174 Section 6.1: the SESS_TERM layout.

#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct SessionTermMessage {
    pub message_flags: SessionTermMessageFlags,
    pub reason_code: SessionTermReasonCode,
}

impl SessionTermMessage {
    fn encode(self, dst: &mut BytesMut) -> Result<(), Error> {
        dst.put_u8(MessageType::SESS_TERM as u8);
        dst.put_u8(self.message_flags.into());
        dst.put_u8(self.reason_code.into());
        Ok(())
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Message>, Error> {
        // header (1) + flags (1) + reason (1) = 3
        if src.len() < 3 {
            Ok(None)
        } else {
            src.advance(1);
            Ok(Some(Message::SessionTerm(SessionTermMessage {
                message_flags: src.get_u8().into(),
                reason_code: src.get_u8().into(),
            })))
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub struct SessionTermMessageFlags {
    pub reply: bool,
    pub reserved: u8,
}

impl From<u8> for SessionTermMessageFlags {
    fn from(value: u8) -> Self {
        let mut flags = Self::default();
        if value & 1 != 0 {
            flags.reply = true;
        }

        flags.reserved = value & 0xFE;
        if flags.reserved != 0 {
            debug!(
                "Parsing session term message with reserved flag bits set: {:#x}",
                flags.reserved
            );
        }
        flags
    }
}

impl From<SessionTermMessageFlags> for u8 {
    fn from(value: SessionTermMessageFlags) -> u8 {
        // Reserved bits are received information; a sender transmits them
        // as 0 (RFC 9174 Section 6.1).
        let mut flags = 0;
        if value.reply {
            flags |= 1;
        }
        flags
    }
}

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub enum SessionTermReasonCode {
    #[default]
    Unknown,
    IdleTimeout,
    VersionMismatch,
    Busy,
    ContactFailure,
    ResourceExhaustion,
    Unassigned(u8),
    Private(u8),
}

impl From<u8> for SessionTermReasonCode {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Unknown,
            1 => Self::IdleTimeout,
            2 => Self::VersionMismatch,
            3 => Self::Busy,
            4 => Self::ContactFailure,
            5 => Self::ResourceExhaustion,
            n @ 6..=0xEF => {
                debug!("Parsing session term message with unassigned reason code: {n}");
                Self::Unassigned(n)
            }
            n @ 0xF0..=0xFF => {
                debug!("Parsing session term message with private reason code: {n}");
                Self::Private(n)
            }
        }
    }
}

impl From<SessionTermReasonCode> for u8 {
    fn from(value: SessionTermReasonCode) -> u8 {
        match value {
            SessionTermReasonCode::Unknown => 0,
            SessionTermReasonCode::IdleTimeout => 1,
            SessionTermReasonCode::VersionMismatch => 2,
            SessionTermReasonCode::Busy => 3,
            SessionTermReasonCode::ContactFailure => 4,
            SessionTermReasonCode::ResourceExhaustion => 5,
            SessionTermReasonCode::Unassigned(n) | SessionTermReasonCode::Private(n) => n,
        }
    }
}

// RFC 9174 Section 6.2: the MSG_REJECT layout.

#[derive(Debug, PartialEq, Eq)]
pub struct MessageRejectMessage {
    pub reason_code: MessageRejectionReasonCode,
    pub rejected_message: u8,
}

impl MessageRejectMessage {
    fn encode(self, dst: &mut BytesMut) -> Result<(), Error> {
        dst.put_u8(MessageType::MSG_REJECT as u8);
        dst.put_u8(self.reason_code.into());
        dst.put_u8(self.rejected_message);
        Ok(())
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Message>, Error> {
        // header (1) + reason (1) + rejected_message (1) = 3
        if src.len() < 3 {
            Ok(None)
        } else {
            src.advance(1);
            Ok(Some(Message::Reject(MessageRejectMessage {
                reason_code: src.get_u8().into(),
                // A rejected message type this entity could not have sent is
                // itself invalid.
                rejected_message: MessageType::try_from(src.get_u8())? as u8,
            })))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRejectionReasonCode {
    UnknownType,
    Unsupported,
    Unexpected,
    Unassigned(u8),
    Private(u8),
}

impl From<u8> for MessageRejectionReasonCode {
    fn from(value: u8) -> Self {
        match value {
            1 => Self::UnknownType,
            2 => Self::Unsupported,
            3 => Self::Unexpected,
            n @ 0 | n @ 4..=0xEF => {
                debug!("Parsing rejection message with unassigned reason code: {n}");
                Self::Unassigned(n)
            }
            n @ 0xF0..=0xFF => {
                debug!("Parsing rejection message with private reason code: {n}");
                Self::Private(n)
            }
        }
    }
}

impl From<MessageRejectionReasonCode> for u8 {
    fn from(value: MessageRejectionReasonCode) -> u8 {
        match value {
            MessageRejectionReasonCode::UnknownType => 1,
            MessageRejectionReasonCode::Unsupported => 2,
            MessageRejectionReasonCode::Unexpected => 3,
            MessageRejectionReasonCode::Unassigned(n) | MessageRejectionReasonCode::Private(n) => n,
        }
    }
}

// RFC 9174 Section 5.2.4: the XFER_REFUSE layout.

#[derive(Debug, PartialEq, Eq)]
pub struct TransferRefuseMessage {
    pub reason_code: TransferRefuseReasonCode,
    pub transfer_id: u64,
}

impl TransferRefuseMessage {
    fn encode(self, dst: &mut BytesMut) -> Result<(), Error> {
        dst.put_u8(MessageType::XFER_REFUSE as u8);
        dst.put_u8(self.reason_code.into());
        dst.put_u64(self.transfer_id);
        Ok(())
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Message>, Error> {
        // header (1) + reason (1) + transfer_id (8) = 10
        if src.len() < 10 {
            Ok(None)
        } else {
            src.advance(1);
            Ok(Some(Message::TransferRefuse(TransferRefuseMessage {
                reason_code: src.get_u8().into(),
                transfer_id: src.get_u64(),
            })))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferRefuseReasonCode {
    Unknown,
    Completed,
    NoResources,
    Retransmit,
    NotAcceptable,
    ExtensionFailure,
    SessionTerminating,
    Unassigned(u8),
    Private(u8),
}

impl From<u8> for TransferRefuseReasonCode {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Unknown,
            1 => Self::Completed,
            2 => Self::NoResources,
            3 => Self::Retransmit,
            4 => Self::NotAcceptable,
            5 => Self::ExtensionFailure,
            6 => Self::SessionTerminating,
            n @ 7..=0xEF => {
                debug!("Parsing transfer refuse message with unassigned reason code: {n}");
                Self::Unassigned(n)
            }
            n @ 0xF0..=0xFF => {
                debug!("Parsing transfer refuse message with private reason code: {n}");
                Self::Private(n)
            }
        }
    }
}

impl From<TransferRefuseReasonCode> for u8 {
    fn from(value: TransferRefuseReasonCode) -> u8 {
        match value {
            TransferRefuseReasonCode::Unknown => 0,
            TransferRefuseReasonCode::Completed => 1,
            TransferRefuseReasonCode::NoResources => 2,
            TransferRefuseReasonCode::Retransmit => 3,
            TransferRefuseReasonCode::NotAcceptable => 4,
            TransferRefuseReasonCode::ExtensionFailure => 5,
            TransferRefuseReasonCode::SessionTerminating => 6,
            TransferRefuseReasonCode::Unassigned(n) | TransferRefuseReasonCode::Private(n) => n,
        }
    }
}

// RFC 9174 Section 5.2.3: the XFER_ACK layout.

#[derive(Debug, PartialEq, Eq)]
pub struct TransferAckMessage {
    pub message_flags: TransferSegmentMessageFlags,
    pub transfer_id: u64,
    pub acknowledged_length: u64,
}

impl TransferAckMessage {
    fn encode(self, dst: &mut BytesMut) -> Result<(), Error> {
        // An XFER_ACK mirrors every flag of the segment it acknowledges,
        // including those this entity cannot decode (RFC 9174 Section 5.2.3).
        let reserved = self.message_flags.reserved;
        dst.put_u8(MessageType::XFER_ACK as u8);
        dst.put_u8(u8::from(self.message_flags) | reserved);
        dst.put_u64(self.transfer_id);
        dst.put_u64(self.acknowledged_length);
        Ok(())
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Message>, Error> {
        // Header 1, flags 1, transfer ID 8, acknowledged length 8.
        if src.len() < 18 {
            Ok(None)
        } else {
            src.advance(1);
            Ok(Some(Message::TransferAck(TransferAckMessage {
                message_flags: src.get_u8().into(),
                transfer_id: src.get_u64(),
                acknowledged_length: src.get_u64(),
            })))
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    SessionInit(SessionInitMessage),
    SessionTerm(SessionTermMessage),
    Keepalive,
    TransferSegment(TransferSegmentMessage),
    TransferAck(TransferAckMessage),
    TransferRefuse(TransferRefuseMessage),
    Reject(MessageRejectMessage),
}

impl Message {
    pub fn message_type(&self) -> MessageType {
        match self {
            Message::SessionInit(_) => MessageType::SESS_INIT,
            Message::SessionTerm(_) => MessageType::SESS_TERM,
            Message::Keepalive => MessageType::KEEPALIVE,
            Message::TransferSegment(_) => MessageType::XFER_SEGMENT,
            Message::TransferAck(_) => MessageType::XFER_ACK,
            Message::TransferRefuse(_) => MessageType::XFER_REFUSE,
            Message::Reject(_) => MessageType::MSG_REJECT,
        }
    }
}

// RFC 9174 Section 5.2.2: the XFER_SEGMENT layout.

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TransferSegmentMessage {
    pub message_flags: TransferSegmentMessageFlags,
    pub transfer_id: u64,
    pub transfer_extensions: Vec<ExtensionItem>,
    pub data: Bytes,
}

impl TransferSegmentMessage {
    fn encode(self, dst: &mut BytesMut) -> Result<(), Error> {
        dst.put_u8(MessageType::XFER_SEGMENT as u8);
        dst.put_u8(self.message_flags.into());
        dst.put_u64(self.transfer_id);
        if self.message_flags.start {
            ExtensionItem::encode_list(self.transfer_extensions, dst)?;
        }
        dst.put_u64(self.data.len() as u64);
        dst.put(self.data);
        Ok(())
    }

    fn decode(src: &mut BytesMut, segment_mru: u64) -> Result<Option<Message>, Error> {
        // header (1) + flags (1) + transfer_id (8) = 10 minimum
        if src.len() < 10 {
            return Ok(None);
        }
        let mut cursor = &src[..];
        cursor.advance(1);
        let message_flags: TransferSegmentMessageFlags = cursor.get_u8().into();
        let transfer_id = cursor.get_u64();

        let mut list = None;
        if message_flags.start {
            if cursor.len() < 4 {
                return Ok(None);
            }
            let list_length = cursor.get_u32();
            let list_start = src.len() - cursor.len();
            let Some(list_length) =
                ExtensionItem::check_list(&mut cursor, list_length, segment_mru)?
            else {
                return Ok(None);
            };
            list = Some(list_start..list_start + list_length);
        }

        if cursor.len() < 8 {
            return Ok(None);
        }
        let data_length = cursor.get_u64();
        // A peer never sends a segment beyond the advertised segment MRU (RFC
        // 9174 Section 4.6), so a longer declared length fails before its data
        // is awaited.
        if data_length > segment_mru {
            return Err(Error::SegmentTooLarge {
                data_length,
                segment_mru,
            });
        }
        let data_length = usize::try_from(data_length).map_err(|_| Error::SegmentTooLarge {
            data_length,
            segment_mru,
        })?;
        if cursor.len() < data_length {
            return Ok(None);
        }

        // The extension values and the data are slices of one buffer.
        let header_length = src.len() - cursor.len();
        let mut message = src.split_to(header_length + data_length).freeze();
        let data = message.split_off(header_length);
        Ok(Some(Message::TransferSegment(TransferSegmentMessage {
            message_flags,
            transfer_id,
            transfer_extensions: list.map_or_else(Vec::new, |list| {
                ExtensionItem::split_list(message.slice(list))
            }),
            data,
        })))
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransferSegmentMessageFlags {
    pub start: bool,
    pub end: bool,
    pub reserved: u8,
}

impl From<u8> for TransferSegmentMessageFlags {
    fn from(value: u8) -> Self {
        let mut flags = Self::default();
        if value & 1 != 0 {
            flags.end = true;
        }
        if value & 2 != 0 {
            flags.start = true;
        }

        flags.reserved = value & 0xFC;
        if flags.reserved != 0 {
            debug!(
                "Parsing transfer segment message with reserved flag bits set: {:#x}",
                flags.reserved
            );
        }
        flags
    }
}

impl From<TransferSegmentMessageFlags> for u8 {
    fn from(value: TransferSegmentMessageFlags) -> u8 {
        // Reserved bits are received information; a sender transmits them
        // as 0 (RFC 9174 Section 5.2.2).
        let mut flags = 0;
        if value.end {
            flags |= 1;
        }
        if value.start {
            flags |= 2;
        }
        flags
    }
}

#[derive(Debug)]
pub struct MessageCodec {
    // RFC 9174 Section 4.6: bounds an inbound XFER_SEGMENT's declared data
    // length.
    segment_mru: u64,
}

impl MessageCodec {
    pub fn new_framed<T: AsyncRead + AsyncWrite + Sized>(
        io: T,
        segment_mru: u64,
    ) -> Framed<T, Self> {
        Self { segment_mru }.framed(io)
    }
}

impl Decoder for MessageCodec {
    type Item = Message;
    type Error = Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if src.is_empty() {
            return Ok(None);
        }

        let before = src.len();

        // The sub-decoders consume the header byte only once the whole message
        // is buffered.
        let result = match src[0].try_into()? {
            MessageType::XFER_SEGMENT => TransferSegmentMessage::decode(src, self.segment_mru),
            MessageType::XFER_ACK => TransferAckMessage::decode(src),
            MessageType::XFER_REFUSE => TransferRefuseMessage::decode(src),
            MessageType::KEEPALIVE => {
                src.advance(1);
                Ok(Some(Message::Keepalive))
            }
            MessageType::SESS_TERM => SessionTermMessage::decode(src),
            MessageType::MSG_REJECT => MessageRejectMessage::decode(src),
            MessageType::SESS_INIT => SessionInitMessage::decode(src, self.segment_mru),
        };

        if let Ok(Some(_)) = &result {
            metrics::counter!("tcpclv4.session.bytes.received")
                .increment((before - src.len()) as u64);
        }

        result
    }
}

impl Encoder<Message> for MessageCodec {
    type Error = Error;

    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
        let before = dst.len();
        let result = match item {
            Message::SessionInit(m) => m.encode(dst),
            Message::SessionTerm(m) => m.encode(dst),
            Message::Keepalive => {
                dst.put_u8(MessageType::KEEPALIVE as u8);
                Ok(())
            }
            Message::TransferSegment(m) => m.encode(dst),
            Message::TransferAck(m) => m.encode(dst),
            Message::TransferRefuse(m) => m.encode(dst),
            Message::Reject(m) => m.encode(dst),
        };
        match &result {
            Ok(()) => metrics::counter!("tcpclv4.session.bytes.sent")
                .increment((dst.len() - before) as u64),
            // A message that fails mid-encode has already put its header,
            // and the writer flushes as it closes.
            Err(_) => dst.truncate(before),
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Large enough that no round-trip payload trips the bound, small enough
    // to exceed without allocating.
    const TEST_SEGMENT_MRU: u64 = 1 << 20;

    fn test_codec() -> MessageCodec {
        MessageCodec {
            segment_mru: TEST_SEGMENT_MRU,
        }
    }

    fn encode_msg(msg: Message) -> BytesMut {
        let mut codec = test_codec();
        let mut buf = BytesMut::new();
        codec.encode(msg, &mut buf).unwrap();
        buf
    }

    fn decode_msg(buf: &[u8]) -> Option<Message> {
        let mut codec = test_codec();
        let mut src = BytesMut::from(buf);
        let msg = codec.decode(&mut src).unwrap();
        if msg.is_some() {
            assert!(
                src.is_empty(),
                "decoder left {} unconsumed bytes",
                src.len()
            );
        }
        msg
    }

    // UT-TCP-01
    #[test]
    fn serdes_keepalive() {
        let buf = encode_msg(Message::Keepalive);
        assert_eq!(&buf[..], &[MessageType::KEEPALIVE as u8]);

        let msg = decode_msg(&buf).unwrap();
        assert!(matches!(msg, Message::Keepalive));
    }

    // UT-TCP-01
    #[test]
    fn serdes_sess_term() {
        let original = SessionTermMessage {
            message_flags: SessionTermMessageFlags {
                reply: true,
                reserved: 0,
            },
            reason_code: SessionTermReasonCode::IdleTimeout,
        };

        let buf = encode_msg(Message::SessionTerm(original.clone()));
        assert_eq!(buf[0], MessageType::SESS_TERM as u8);
        assert_eq!(buf.len(), 3); // header + flags + reason

        let Message::SessionTerm(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected SessionTerm")
        };
        assert!(msg.message_flags.reply);
        assert_eq!(msg.reason_code, SessionTermReasonCode::IdleTimeout);
    }

    // UT-TCP-01
    #[test]
    fn serdes_sess_init_basic() {
        let original = SessionInitMessage {
            keepalive_interval: 60,
            segment_mru: 16384,
            transfer_mru: 0x4000_0000,
            node_id: Some("ipn:1.0".parse().unwrap()),
            session_extensions: vec![],
        };

        let buf = encode_msg(Message::SessionInit(original));
        assert_eq!(buf[0], MessageType::SESS_INIT as u8);

        let Message::SessionInit(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected SessionInit")
        };
        assert_eq!(msg.keepalive_interval, 60);
        assert_eq!(msg.segment_mru, 16384);
        assert_eq!(msg.transfer_mru, 0x4000_0000);
        assert_eq!(msg.node_id.unwrap().to_string(), "ipn:1.0");
        assert!(msg.session_extensions.is_empty());
    }

    // UT-TCP-01
    #[test]
    fn serdes_sess_init_no_node_id() {
        let original = SessionInitMessage {
            keepalive_interval: 0,
            segment_mru: 1024,
            transfer_mru: 1024,
            node_id: None,
            session_extensions: vec![],
        };

        let buf = encode_msg(Message::SessionInit(original));
        let Message::SessionInit(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected SessionInit")
        };
        assert!(msg.node_id.is_none());
        assert_eq!(msg.keepalive_interval, 0);
    }

    // UT-TCP-01
    #[test]
    fn serdes_sess_init_with_extension() {
        let ext_data = Bytes::from_static(b"\x01\x02\x03\x04");
        let original = SessionInitMessage {
            keepalive_interval: 30,
            segment_mru: 8192,
            transfer_mru: 65536,
            node_id: Some("ipn:2.0".parse().unwrap()),
            session_extensions: vec![ExtensionItem {
                item_flags: ExtensionItemFlags {
                    critical: true,
                    reserved: 0,
                },
                item_type: 0x00FF,
                item_value: ext_data.clone(),
            }],
        };

        let buf = encode_msg(Message::SessionInit(original));
        let Message::SessionInit(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected SessionInit")
        };
        assert_eq!(msg.session_extensions.len(), 1);
        let ext = &msg.session_extensions[0];
        assert!(ext.item_flags.critical);
        assert_eq!(ext.item_type, 0x00FF);
        assert_eq!(ext.item_value.len(), 4);
        assert_eq!(&ext.item_value[..], &ext_data[..]);
    }

    // UT-TCP-01
    #[test]
    fn serdes_xfer_segment() {
        let payload = Bytes::from_static(b"hello bundle");
        let original = TransferSegmentMessage {
            message_flags: TransferSegmentMessageFlags {
                start: true,
                end: true,
                reserved: 0,
            },
            transfer_id: 42,
            transfer_extensions: vec![],
            data: payload.clone(),
        };

        let buf = encode_msg(Message::TransferSegment(original));
        assert_eq!(buf[0], MessageType::XFER_SEGMENT as u8);

        let Message::TransferSegment(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected TransferSegment")
        };
        assert!(msg.message_flags.start);
        assert!(msg.message_flags.end);
        assert_eq!(msg.transfer_id, 42);
        assert_eq!(&msg.data[..], b"hello bundle");
    }

    // UT-TCP-01
    #[test]
    fn serdes_xfer_ack() {
        let buf = encode_msg(Message::TransferAck(TransferAckMessage {
            message_flags: TransferSegmentMessageFlags {
                start: false,
                end: true,
                reserved: 0,
            },
            transfer_id: 99,
            acknowledged_length: 1000,
        }));
        assert_eq!(buf.len(), 18); // header(1) + flags(1) + id(8) + length(8)

        let Message::TransferAck(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected TransferAck")
        };
        assert_eq!(msg.transfer_id, 99);
        assert_eq!(msg.acknowledged_length, 1000);
        assert!(msg.message_flags.end);
    }

    // UT-TCP-01
    #[test]
    fn serdes_xfer_refuse() {
        let buf = encode_msg(Message::TransferRefuse(TransferRefuseMessage {
            reason_code: TransferRefuseReasonCode::NoResources,
            transfer_id: 7,
        }));
        assert_eq!(buf.len(), 10); // header(1) + reason(1) + id(8)

        let Message::TransferRefuse(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected TransferRefuse")
        };
        assert_eq!(msg.transfer_id, 7);
        assert_eq!(msg.reason_code, TransferRefuseReasonCode::NoResources);
    }

    // UT-TCP-01
    #[test]
    fn serdes_invalid_message_type() {
        let mut src = BytesMut::from(&[0xFF_u8][..]);
        assert!(matches!(
            test_codec().decode(&mut src),
            Err(Error::InvalidMessageType(0xFF))
        ));
    }

    // UT-TCP-01: the hand-computed consumed counts frame the next message.
    #[test]
    fn serdes_back_to_back_messages() {
        let mut codec = test_codec();
        let mut buf = BytesMut::new();
        codec
            .encode(
                Message::SessionInit(SessionInitMessage {
                    keepalive_interval: 15,
                    segment_mru: 4096,
                    transfer_mru: 8192,
                    node_id: Some("ipn:3.0".parse().unwrap()),
                    session_extensions: vec![ExtensionItem {
                        item_flags: ExtensionItemFlags::default(),
                        item_type: 0x0001,
                        item_value: Bytes::from_static(b"\xAA\xBB"),
                    }],
                }),
                &mut buf,
            )
            .unwrap();
        codec
            .encode(
                Message::TransferSegment(TransferSegmentMessage {
                    message_flags: TransferSegmentMessageFlags {
                        start: true,
                        end: true,
                        reserved: 0,
                    },
                    transfer_id: 11,
                    transfer_extensions: vec![],
                    data: Bytes::from_static(b"payload"),
                }),
                &mut buf,
            )
            .unwrap();
        codec.encode(Message::Keepalive, &mut buf).unwrap();

        let Some(Message::SessionInit(first)) = codec.decode(&mut buf).unwrap() else {
            panic!("expected SessionInit")
        };
        assert_eq!(first.node_id.unwrap().to_string(), "ipn:3.0");
        assert_eq!(first.session_extensions.len(), 1);

        let Some(Message::TransferSegment(second)) = codec.decode(&mut buf).unwrap() else {
            panic!("expected TransferSegment")
        };
        assert_eq!(second.transfer_id, 11);
        assert_eq!(&second.data[..], b"payload");

        let Some(Message::Keepalive) = codec.decode(&mut buf).unwrap() else {
            panic!("expected Keepalive")
        };
        assert!(buf.is_empty());
    }

    // UT-TCP-01
    #[test]
    fn serdes_incomplete_returns_none() {
        let msg = decode_msg(&[MessageType::SESS_TERM as u8, 0x00]);
        assert!(msg.is_none());
    }

    // UT-TCP-01: an off-by-one in a length guard panics the buffer read.
    #[test]
    fn every_prefix_of_each_message_returns_none() {
        let corpus = [
            Message::SessionInit(SessionInitMessage {
                keepalive_interval: 15,
                segment_mru: 4096,
                transfer_mru: 8192,
                node_id: Some("ipn:3.0".parse().unwrap()),
                session_extensions: vec![ExtensionItem {
                    item_flags: ExtensionItemFlags::default(),
                    item_type: 0x0001,
                    item_value: Bytes::from_static(b"\xAA\xBB"),
                }],
            }),
            Message::SessionTerm(SessionTermMessage::default()),
            Message::TransferSegment(TransferSegmentMessage {
                message_flags: TransferSegmentMessageFlags {
                    start: true,
                    end: true,
                    reserved: 0,
                },
                transfer_id: 11,
                transfer_extensions: vec![ExtensionItem {
                    item_flags: ExtensionItemFlags::default(),
                    item_type: 0x0001,
                    item_value: Bytes::from_static(&[0; 8]),
                }],
                data: Bytes::from_static(b"payload"),
            }),
            Message::TransferAck(TransferAckMessage {
                message_flags: TransferSegmentMessageFlags::default(),
                transfer_id: 99,
                acknowledged_length: 1000,
            }),
            Message::TransferRefuse(TransferRefuseMessage {
                reason_code: TransferRefuseReasonCode::NoResources,
                transfer_id: 7,
            }),
            Message::Reject(MessageRejectMessage {
                reason_code: MessageRejectionReasonCode::Unexpected,
                rejected_message: MessageType::KEEPALIVE as u8,
            }),
        ];

        for msg in corpus {
            let name = format!("{:?}", msg.message_type());
            let buf = encode_msg(msg);
            for prefix_len in 0..buf.len() {
                let mut src = BytesMut::from(&buf[..prefix_len]);
                let msg = test_codec().decode(&mut src).unwrap_or_else(|e| {
                    panic!("{name}: prefix of {prefix_len} bytes errored: {e}")
                });
                assert!(
                    msg.is_none(),
                    "{name}: prefix of {prefix_len} bytes decoded to a message"
                );
                assert_eq!(
                    src.len(),
                    prefix_len,
                    "{name}: prefix of {prefix_len} bytes was partially consumed"
                );
            }
        }
    }

    fn sess_init_prelude() -> BytesMut {
        let mut buf = BytesMut::new();
        buf.put_u8(MessageType::SESS_INIT as u8);
        buf.put_u16(0); // keepalive interval
        buf.put_u64(1024); // segment MRU
        buf.put_u64(1024); // transfer MRU
        buf.put_u16(0); // node ID length
        buf
    }

    // UT-TCP-01, RFC 9174 Section 4.6.
    #[test]
    fn sess_init_extension_overrunning_declared_length_errors_before_its_value_arrives() {
        let mut buf = sess_init_prelude();
        buf.put_u32(100); // declared list length
        buf.put_u8(0); // item flags
        buf.put_u16(0x00FF); // item type
        buf.put_u16(200); // item length overruns the declared list
        // Neither the item's value nor the rest of the list has arrived.

        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::InvalidExtensionLength)
        ));
    }

    // UT-TCP-01, RFC 9174 Section 4.6.
    #[test]
    fn sess_init_extension_overrunning_declared_length_errors() {
        let mut buf = sess_init_prelude();
        buf.put_u32(5); // declared list length: one header-only item
        buf.put_u8(0); // item flags
        buf.put_u16(0x00FF); // item type
        buf.put_u16(200); // item length overruns the declared list
        buf.put_bytes(0, 200);

        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::InvalidExtensionLength)
        ));
    }

    // UT-TCP-01: consumed without its residue, the residue would be parsed as
    // the next header.
    #[test]
    fn sess_init_trailing_extension_residue_is_rejected() {
        let mut buf = sess_init_prelude();
        buf.put_u32(3); // declared list length below the 5-byte item header
        buf.put_bytes(0xAA, 3);
        buf.put_u8(MessageType::KEEPALIVE as u8); // next message on the stream

        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::InvalidExtensionLength)
        ));
    }

    // The START segment's twin of the SESS_INIT residue case: consumed without
    // its residue, the residue would be parsed as the next message's header.
    #[test]
    fn xfer_segment_trailing_extension_residue_is_rejected() {
        let mut buf = BytesMut::new();
        buf.put_u8(MessageType::XFER_SEGMENT as u8);
        buf.put_u8(0x02); // START, so an extension list follows
        buf.put_u64(1); // transfer id
        buf.put_u32(3); // declared list length below the 5-byte item header
        buf.put_bytes(0xAA, 3);
        buf.put_u8(MessageType::KEEPALIVE as u8); // next message on the stream

        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::InvalidExtensionLength)
        ));
    }

    // UT-TCP-01, RFC 9174 Section 4.8: a zero-length item is one 5-byte
    // header, the loop's boundary.
    #[test]
    fn sess_init_zero_length_extension_round_trips() {
        let buf = encode_msg(Message::SessionInit(SessionInitMessage {
            keepalive_interval: 0,
            segment_mru: 1024,
            transfer_mru: 1024,
            node_id: None,
            session_extensions: vec![ExtensionItem {
                item_flags: ExtensionItemFlags::default(),
                item_type: 0x00AB,
                item_value: Bytes::new(),
            }],
        }));

        let Message::SessionInit(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected SessionInit")
        };
        assert_eq!(msg.session_extensions.len(), 1);
        assert_eq!(msg.session_extensions[0].item_type, 0x00AB);
        assert_eq!(msg.session_extensions[0].item_value.len(), 0);
        assert!(msg.session_extensions[0].item_value.is_empty());
    }

    #[test]
    fn sess_init_non_utf8_node_id_errors() {
        let mut buf = BytesMut::new();
        buf.put_u8(MessageType::SESS_INIT as u8);
        buf.put_u16(0); // keepalive interval
        buf.put_u64(1024); // segment MRU
        buf.put_u64(1024); // transfer MRU
        buf.put_u16(2); // node ID length
        buf.put_slice(&[0xFF, 0xFE]); // not UTF-8
        buf.put_u32(0); // extension list length

        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::InvalidNodeIdUtf8(_))
        ));
    }

    // UT-TCP-01, RFC 9174 Section 5.2.5: the KEEPALIVE after it pins the
    // consumed count.
    #[test]
    fn serdes_xfer_segment_with_transfer_extension() {
        const EXT_VALUE: [u8; 8] = [0, 0, 0, 0, 0, 0, 0x30, 0x39];
        fn segment() -> TransferSegmentMessage {
            TransferSegmentMessage {
                message_flags: TransferSegmentMessageFlags {
                    start: true,
                    end: true,
                    reserved: 0,
                },
                transfer_id: 42,
                transfer_extensions: vec![ExtensionItem {
                    item_flags: ExtensionItemFlags {
                        critical: false,
                        reserved: 0,
                    },
                    item_type: 0x0001,
                    item_value: Bytes::from_static(&EXT_VALUE),
                }],
                data: Bytes::from_static(b"hello bundle"),
            }
        }

        let buf = encode_msg(Message::TransferSegment(segment()));
        let Message::TransferSegment(msg) = decode_msg(&buf).unwrap() else {
            panic!("expected TransferSegment")
        };
        assert_eq!(msg.transfer_id, 42);
        assert_eq!(&msg.data[..], b"hello bundle");
        assert_eq!(msg.transfer_extensions.len(), 1);
        let ext = &msg.transfer_extensions[0];
        assert!(!ext.item_flags.critical);
        assert_eq!(ext.item_type, 0x0001);
        assert_eq!(ext.item_value.len(), 8);
        assert_eq!(&ext.item_value[..], &EXT_VALUE);

        let mut codec = test_codec();
        let mut buf = BytesMut::new();
        codec
            .encode(Message::TransferSegment(segment()), &mut buf)
            .unwrap();
        codec.encode(Message::Keepalive, &mut buf).unwrap();

        let Some(Message::TransferSegment(first)) = codec.decode(&mut buf).unwrap() else {
            panic!("expected TransferSegment")
        };
        assert_eq!(first.transfer_extensions.len(), 1);
        assert_eq!(&first.data[..], b"hello bundle");
        let Some(Message::Keepalive) = codec.decode(&mut buf).unwrap() else {
            panic!("expected Keepalive")
        };
        assert!(buf.is_empty());
    }

    fn xfer_segment_header(data_length: u64) -> BytesMut {
        let mut buf = BytesMut::new();
        buf.put_u8(MessageType::XFER_SEGMENT as u8);
        buf.put_u8(0x01); // END, so no extension list follows the header
        buf.put_u64(1); // transfer id
        buf.put_u64(data_length);
        buf
    }

    // UT-TCP-01: the bound is inclusive.
    #[test]
    fn xfer_segment_huge_data_length_is_rejected() {
        for data_length in [u64::MAX, TEST_SEGMENT_MRU + 1] {
            let mut buf = xfer_segment_header(data_length);
            assert!(
                matches!(
                    test_codec().decode(&mut buf),
                    Err(Error::SegmentTooLarge {
                        data_length: got,
                        segment_mru: TEST_SEGMENT_MRU,
                    }) if got == data_length
                ),
                "data length {data_length} must be rejected"
            );
        }

        let mut buf = xfer_segment_header(TEST_SEGMENT_MRU);
        buf.put_bytes(0x42, usize::try_from(TEST_SEGMENT_MRU).unwrap());
        let Some(Message::TransferSegment(msg)) = test_codec().decode(&mut buf).unwrap() else {
            panic!("expected TransferSegment")
        };
        assert_eq!(msg.data.len() as u64, TEST_SEGMENT_MRU);
        assert!(buf.is_empty());
    }

    // UT-TCP-01
    #[test]
    fn serdes_msg_reject() {
        let cases = [
            (1u8, MessageRejectionReasonCode::UnknownType),
            (2, MessageRejectionReasonCode::Unsupported),
            (3, MessageRejectionReasonCode::Unexpected),
            (0, MessageRejectionReasonCode::Unassigned(0)),
            (42, MessageRejectionReasonCode::Unassigned(42)),
            (0xF5, MessageRejectionReasonCode::Private(0xF5)),
        ];

        for (byte, expected) in cases {
            let code: MessageRejectionReasonCode = byte.into();
            assert_eq!(code, expected, "wrong variant for byte {byte}");
            assert_eq!(u8::from(code), byte, "round-trip failed for {expected:?}");

            let buf = encode_msg(Message::Reject(MessageRejectMessage {
                reason_code: code,
                rejected_message: MessageType::KEEPALIVE as u8,
            }));
            assert_eq!(buf.len(), 3); // header + reason + rejected message

            let Message::Reject(msg) = decode_msg(&buf).unwrap() else {
                panic!("expected Reject")
            };
            assert_eq!(msg.reason_code, expected);
            assert_eq!(msg.rejected_message, MessageType::KEEPALIVE as u8);
        }

        let mut buf = BytesMut::from(&[MessageType::MSG_REJECT as u8, 1, 0xFF][..]);
        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::InvalidMessageType(0xFF))
        ));
    }

    // RFC 9174 Sections 4.8, 5.2.2, 5.2.5 and 6.1.
    #[test]
    fn flags_capture_reserved_bits_and_encode_them_as_zero() {
        let flags = ExtensionItemFlags::from(0xFF);
        assert!(flags.critical);
        assert_eq!(flags.reserved, 0xFE);
        assert_eq!(u8::from(flags), 0x01);

        let flags = SessionTermMessageFlags::from(0xFF);
        assert!(flags.reply);
        assert_eq!(flags.reserved, 0xFE);
        assert_eq!(u8::from(flags), 0x01);

        let flags = TransferSegmentMessageFlags::from(0xFF);
        assert!(flags.start);
        assert!(flags.end);
        assert_eq!(flags.reserved, 0xFC);
        assert_eq!(u8::from(flags), 0x03);

        let flags = ExtensionItemFlags::from(0xFF);
        assert!(flags.critical);
        assert_eq!(flags.reserved, 0xFE);
        assert_eq!(u8::from(flags), 0x01);
    }

    // RFC 9174 Section 5.2.3: an XFER_ACK mirrors the segment's flags, the
    // reserved bits included.
    #[test]
    fn xfer_ack_mirrors_every_segment_flag() {
        let buf = encode_msg(Message::TransferAck(TransferAckMessage {
            message_flags: TransferSegmentMessageFlags::from(0xFF),
            transfer_id: 1,
            acknowledged_length: 1,
        }));
        assert_eq!(buf[1], 0xFF);
    }

    // UT-TCP-05
    #[test]
    fn reason_code_sess_term_round_trip() {
        let cases = [
            (0u8, SessionTermReasonCode::Unknown),
            (1, SessionTermReasonCode::IdleTimeout),
            (2, SessionTermReasonCode::VersionMismatch),
            (3, SessionTermReasonCode::Busy),
            (4, SessionTermReasonCode::ContactFailure),
            (5, SessionTermReasonCode::ResourceExhaustion),
        ];

        for (byte, expected) in &cases {
            let code: SessionTermReasonCode = (*byte).into();
            assert_eq!(code, *expected, "wrong variant for byte {byte}");
            let octet: u8 = code.into();
            assert_eq!(octet, *byte, "round-trip failed for {expected:?}");
        }
    }

    // UT-TCP-05
    #[test]
    fn reason_code_xfer_refuse_round_trip() {
        let cases: Vec<(u8, TransferRefuseReasonCode)> = vec![
            (0, TransferRefuseReasonCode::Unknown),
            (1, TransferRefuseReasonCode::Completed),
            (2, TransferRefuseReasonCode::NoResources),
            (3, TransferRefuseReasonCode::Retransmit),
            (4, TransferRefuseReasonCode::NotAcceptable),
            (5, TransferRefuseReasonCode::ExtensionFailure),
            (6, TransferRefuseReasonCode::SessionTerminating),
        ];

        for (byte, expected) in &cases {
            let code: TransferRefuseReasonCode = (*byte).into();
            assert_eq!(code, *expected, "wrong variant for byte {byte}");
            let octet: u8 = code.into();
            assert_eq!(octet, *byte, "round-trip failed for {expected:?}");
        }
    }

    // UT-TCP-05
    #[test]
    fn reason_code_unassigned_and_private() {
        // 7..=0xEF is unassigned.
        let code: SessionTermReasonCode = 42u8.into();
        assert!(matches!(code, SessionTermReasonCode::Unassigned(42)));
        assert_eq!(u8::from(code), 42);

        // 0xF0..=0xFF is private.
        let code: SessionTermReasonCode = 0xF5u8.into();
        assert!(matches!(code, SessionTermReasonCode::Private(0xF5)));
        assert_eq!(u8::from(code), 0xF5);
    }

    // A list one byte past the bound fails as its length is read: without the
    // check the decoder returns `Ok(None)` and buffers the peer's stream until
    // the list arrives.
    #[test]
    fn extension_list_past_the_segment_mru_is_rejected() {
        let list_length = TEST_SEGMENT_MRU + 1;

        let mut buf = BytesMut::new();
        buf.put_u8(MessageType::SESS_INIT as u8);
        buf.put_u16(0); // keepalive interval
        buf.put_u64(1024); // segment MRU
        buf.put_u64(1024); // transfer MRU
        buf.put_u16(0); // node ID length
        buf.put_u32(u32::try_from(list_length).unwrap());
        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::ExtensionListTooLong {
                list_length: got,
                segment_mru: TEST_SEGMENT_MRU,
            }) if got == list_length
        ));

        let mut buf = BytesMut::new();
        buf.put_u8(MessageType::XFER_SEGMENT as u8);
        buf.put_u8(0x02); // START, so an extension list follows
        buf.put_u64(1); // transfer id
        buf.put_u32(u32::try_from(list_length).unwrap());
        assert!(matches!(
            test_codec().decode(&mut buf),
            Err(Error::ExtensionListTooLong {
                list_length: got,
                segment_mru: TEST_SEGMENT_MRU,
            }) if got == list_length
        ));
    }

    // UT-TCP-01, RFC 9174 Sections 4.6 and 4.8.
    #[test]
    fn an_encoded_extension_list_length_counts_the_items_it_precedes() {
        let buf = encode_msg(Message::SessionInit(SessionInitMessage {
            keepalive_interval: 60,
            segment_mru: TEST_SEGMENT_MRU,
            transfer_mru: TEST_SEGMENT_MRU,
            node_id: None,
            session_extensions: vec![
                ExtensionItem {
                    item_flags: ExtensionItemFlags::default(),
                    item_type: 0x0001,
                    item_value: Bytes::from_static(&[1, 2, 3]),
                },
                ExtensionItem {
                    item_flags: ExtensionItemFlags::default(),
                    item_type: 0x0002,
                    item_value: Bytes::from_static(&[9]),
                },
            ],
        }));

        // Header 1, keepalive 2, segment MRU 8, transfer MRU 8, node ID
        // length 2.
        let list_length = u32::from_be_bytes(buf[21..25].try_into().unwrap());
        assert_eq!(list_length, (5 + 3) + (5 + 1));
        assert_eq!(buf.len(), 25 + list_length as usize);
        // The second item's own length field agrees with its value.
        assert_eq!(u16::from_be_bytes(buf[36..38].try_into().unwrap()), 1);
    }

    // UT-TCP-01, RFC 9174 Sections 4.6 and 4.8.
    #[test]
    fn an_extension_item_beyond_a_u16_length_is_refused_by_the_encoder() {
        let mut dst = BytesMut::new();
        let err = test_codec()
            .encode(
                Message::SessionInit(SessionInitMessage {
                    node_id: None,
                    session_extensions: vec![ExtensionItem {
                        item_flags: ExtensionItemFlags::default(),
                        item_type: 0x0001,
                        item_value: Bytes::from(vec![0; usize::from(u16::MAX) + 1]),
                    }],
                    ..Default::default()
                }),
                &mut dst,
            )
            .expect_err("an item longer than its length field must not be encoded");

        assert!(matches!(err, Error::ExtensionItemTooLong(65536)));
    }

    // UT-TCP-01: the writer flushes what it has when it closes.
    #[test]
    fn a_failed_encode_leaves_the_buffer_as_it_found_it() {
        let mut dst = BytesMut::from(&b"an encoded message"[..]);
        test_codec()
            .encode(
                Message::SessionInit(SessionInitMessage {
                    session_extensions: vec![ExtensionItem {
                        item_flags: ExtensionItemFlags::default(),
                        item_type: 0x0001,
                        item_value: Bytes::from(vec![0; usize::from(u16::MAX) + 1]),
                    }],
                    ..Default::default()
                }),
                &mut dst,
            )
            .expect_err("an item longer than its length field must not be encoded");

        assert_eq!(dst, &b"an encoded message"[..]);
    }

    // UT-TCP-01, RFC 9174 Section 4.6.
    #[test]
    fn a_node_id_beyond_a_u16_length_is_refused_by_the_encoder() {
        let node_id: NodeId = format!("dtn://{}/", "a".repeat(usize::from(u16::MAX)))
            .parse()
            .unwrap();
        let err = test_codec()
            .encode(
                Message::SessionInit(SessionInitMessage {
                    node_id: Some(node_id),
                    ..Default::default()
                }),
                &mut BytesMut::new(),
            )
            .expect_err("a node ID longer than its length field must not be encoded");

        assert!(matches!(err, Error::NodeIdTooLong(65542)));
    }
}
