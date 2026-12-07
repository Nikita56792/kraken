use std::io::{Cursor, Read};
use std::sync::Arc;

use anyhow::anyhow;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use tracing::{debug, error, trace, warn};

use crate::context::RPCContext;
use crate::rpc::*;
use crate::transaction_tracker::BeginResult;
use crate::xdr::*;
use crate::{mount, mount_handlers, nfs, nfs_handlers, portmap, portmap_handlers};

/// Cache serialized replies up to 4 KiB in the duplicate request cache so retransmitted
/// metadata/mutation RPCs get their exact original reply without caching large READ payloads.
const MAX_CACHED_REPLY: usize = 4096;

// Information from RFC 5531
// https://datatracker.ietf.org/doc/html/rfc5531

const NFS_ACL_PROGRAM: u32 = 100227;
const NFS_ID_MAP_PROGRAM: u32 = 100270;
const NFS_METADATA_PROGRAM: u32 = 200024;

async fn handle_rpc(
    input: &mut impl Read,
    output: &mut Vec<u8>,
    context: &RPCContext,
) -> Result<bool, anyhow::Error> {
    let mut recv = rpc_msg::default();
    recv.deserialize(input)?;
    let xid = recv.xid;
    if let rpc_body::CALL(call) = recv.body {
        // kraken: the AUTH_UNIX credentials are not consulted by any handler (the volume is
        // exported to the local user), so they are not decoded per request.
        if call.rpcvers != 2 {
            warn!("Invalid RPC version {} != 2", call.rpcvers);
            rpc_vers_mismatch(xid).serialize(output)?;
            return Ok(true);
        }

        let tx_guard = match context.transaction_tracker.begin(xid, context.conn_id) {
            BeginResult::New(guard) => guard,
            BeginResult::InProgress => {
                // Retransmission while still executing: original task will send the reply.
                debug!("Retransmission in progress, xid: {}, client_addr: {}, call: {:?}", xid, context.client_addr, call);
                return Ok(false);
            }
            BeginResult::Replay(cached) => {
                debug!("Replaying completed xid: {}, client_addr: {}", xid, context.client_addr);
                output.extend_from_slice(&cached);
                return Ok(true);
            }
        };

        let start = output.len();
        let res = if call.prog == nfs::PROGRAM {
            nfs_handlers::handle_nfs(xid, call, input, output, context).await
        } else if call.prog == portmap::PROGRAM {
            portmap_handlers::handle_portmap(xid, call, input, output, context)
        } else if call.prog == mount::PROGRAM {
            mount_handlers::handle_mount(xid, call, input, output, context).await
        } else if call.prog == NFS_ACL_PROGRAM
            || call.prog == NFS_ID_MAP_PROGRAM
            || call.prog == NFS_METADATA_PROGRAM
        {
            trace!("ignoring NFS_ACL packet");
            prog_unavail_reply_message(xid).serialize(output)?;
            Ok(())
        } else {
            warn!("Unknown RPC Program number {} != {}", call.prog, nfs::PROGRAM);
            prog_unavail_reply_message(xid).serialize(output)?;
            Ok(())
        };

        match res {
            Ok(()) => {
                let cached = if output.len() - start <= MAX_CACHED_REPLY {
                    Some(output[start..].to_vec())
                } else {
                    None
                };
                tx_guard.complete(cached);
                Ok(true)
            }
            Err(e) => {
                drop(tx_guard);
                Err(e)
            }
        }
    } else {
        error!("Unexpectedly received a Reply instead of a Call");
        Err(anyhow!("Bad RPC Call format"))
    }
}

/// RFC 1057 Section 10
/// When RPC messages are passed on top of a byte stream transport
/// protocol (like TCP), it is necessary to delimit one message from
/// another in order to detect and possibly recover from protocol errors.
/// This is called record marking (RM).  Sun uses this RM/TCP/IP
/// transport for passing RPC messages on TCP streams.  One RPC message
/// fits into one RM record.
///
/// A record is composed of one or more record fragments.  A record
/// fragment is a four-byte header followed by 0 to (2**31) - 1 bytes of
/// fragment data.  The bytes encode an unsigned binary number; as with
/// XDR integers, the byte order is from highest to lowest.  The number
/// encodes two values -- a boolean which indicates whether the fragment
/// is the last fragment of the record (bit value 1 implies the fragment
/// is the last fragment) and a 31-bit unsigned binary value which is the
/// length in bytes of the fragment's data.  The boolean value is the
/// highest-order bit of the header; the length is the 31 low-order bits.
/// (Note that this record specification is NOT in XDR standard form!)
///
/// kraken: reads straight from the (buffered) socket instead of an in-memory DuplexStream
/// relay, which cost one extra copy and one extra task wake-up per request.
pub async fn read_fragment<R: AsyncRead + Unpin>(socket: &mut R, append_to: &mut Vec<u8>) -> Result<bool, anyhow::Error> {
    const MAX_RPC_RECORD: usize = 32 << 20;
    let mut header_buf = [0_u8; 4];
    socket.read_exact(&mut header_buf).await?;
    let fragment_header = u32::from_be_bytes(header_buf);
    let is_last = (fragment_header & (1 << 31)) > 0;
    let length = (fragment_header & ((1 << 31) - 1)) as usize;
    if length > MAX_RPC_RECORD || append_to.len().saturating_add(length) > MAX_RPC_RECORD {
        return Err(anyhow!("RPC fragment too large: {} bytes (total {})", length, append_to.len().saturating_add(length)));
    }
    trace!("Reading fragment length:{}, last:{}", length, is_last);
    let start_offset = append_to.len();
    append_to.resize(append_to.len() + length, 0);
    socket.read_exact(&mut append_to[start_offset..]).await?;
    trace!("Finishing Reading fragment length:{}, last:{}", length, is_last);
    Ok(is_last)
}

/// Bytes reserved at the front of every reply buffer for the record-marking header, so that a
/// reply is one contiguous buffer (header + body) and needs a single write.
pub const FRAGMENT_HEADER_LEN: usize = 4;

/// A complete reply record: 4-byte record-marking header followed by the RPC reply.
pub type SocketMessageType = Result<Vec<u8>, anyhow::Error>;

/// Handles one complete RPC record on its own task; the framed reply (if any) is queued on
/// `permit` for the connection's writer.
pub fn dispatch_rpc(fragment: Vec<u8>, context: Arc<RPCContext>, permit: mpsc::OwnedPermit<SocketMessageType>) {
    tokio::spawn(async move {
        let mut write_buf: Vec<u8> = Vec::with_capacity(256);
        write_buf.resize(FRAGMENT_HEADER_LEN, 0);
        let maybe_reply = handle_rpc(&mut Cursor::new(fragment), &mut write_buf, &context).await;
        match maybe_reply {
            Err(e) => {
                error!("RPC Error: {:?}", e);
                permit.send(Err(e));
            },
            Ok(true) => {
                let body_len = write_buf.len() - FRAGMENT_HEADER_LEN;
                assert!(body_len < (1 << 31));
                // set the last flag
                let fragment_header = body_len as u32 | (1 << 31);
                write_buf[..FRAGMENT_HEADER_LEN].copy_from_slice(&fragment_header.to_be_bytes());
                permit.send(Ok(write_buf));
            },
            Ok(false) => {
                // do not reply; permit drops and frees capacity
            },
        }
    });
}
