use crate::model::{Peer, ShareId};
use serde::{Deserialize, Serialize};

pub(super) const MAGIC: &[u8] = b"BLUGIT/3\n";

// Only sent inside the Noise channel, in this order for a new device.
pub(super) const PENDING: &[u8] = b"waiting for host approval";
pub(super) const DENIED: &[u8] = b"registration declined";
pub(super) const EXPIRED: &[u8] = b"approval expired";
pub(super) const APPROVED: &[u8] = b"approved";
pub(super) const CONFIRM: &[u8] = b"register this device";
pub(super) const ACCEPTED: &[u8] = b"registered";
pub(super) const ACK: &[u8] = b"registration saved";
pub(super) const DONE: &[u8] = b"registration complete";

// Reasons in `Response::Rejected`. These texts are part of the protocol: guests
// recognize them, and 1.0.x guests show them as they are. A separate code cannot
// be added, because those guests refuse a response with an unknown field.
pub(super) const WRONG_SHARE: &str = "share ID does not match the hosted repository";
pub(super) const BUSY: &str = "another registration is pending";

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Enroll,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub operation: Operation,
    pub share: Option<ShareId>,
    pub peer: Peer,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reply {
    pub share: ShareId,
    pub host: Peer,
    pub nonce: [u8; 16],
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "status", deny_unknown_fields)]
pub(super) enum Response {
    Ready { reply: Reply },
    Rejected { reason: String },
}
pub(super) fn transcript(request: &Request, reply: &Reply) -> anyhow::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "blugit/v3/enrollment",
        request,
        reply,
    ))?)
}
