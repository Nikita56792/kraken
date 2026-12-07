use std::io::{self, IoSlice};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow;
use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tracing::{debug, error, info};

use crate::context::RPCContext;
use crate::rpcwire::*;
use crate::transaction_tracker::TransactionTracker;
use crate::vfs::NFSFileSystem;

/// A NFS Tcp Connection Handler
pub struct NFSTcpListener<T: NFSFileSystem + Send + Sync + 'static> {
    listener: TcpListener,
    port: u16,
    arcfs: Arc<T>,
    mount_signal: Option<mpsc::Sender<bool>>,
    export_name: Arc<String>,
    transaction_tracker: Arc<TransactionTracker>,
}

pub fn generate_host_ip(hostnum: u16) -> String {
    format!("127.88.{}.{}", ((hostnum >> 8) & 0xFF) as u8, (hostnum & 0xFF) as u8)
}

/// processes an established socket
///
/// kraken: the original relayed socket bytes through an in-memory DuplexStream to a second
/// task (one extra copy and wake-up per request) and wrote every reply with two `write_all`
/// calls (header, body) from a `select!` loop shared with the reader. Now the socket is split:
/// the reader parses record fragments straight off a buffered read half and spawns one task
/// per RPC; the writer drains the reply queue and pushes everything that is ready with one
/// vectored write, so a burst of small replies costs one syscall instead of two per reply.
async fn process_socket(socket: tokio::net::TcpStream, context: RPCContext) -> Result<(), anyhow::Error> {
    let _ = socket.set_nodelay(true);
    let (read_half, mut write_half) = socket.into_split();
    let (reply_send, mut reply_recv) = mpsc::channel::<SocketMessageType>(256);
    let context = Arc::new(context);

    let reader = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::with_capacity(256 * 1024, read_half);
        let mut cur_fragment: Vec<u8> = Vec::new();
        loop {
            match read_fragment(&mut reader, &mut cur_fragment).await {
                Ok(true) => {
                    let fragment = std::mem::take(&mut cur_fragment);
                    let Ok(permit) = reply_send.clone().reserve_owned().await else {
                        break;
                    };
                    dispatch_rpc(fragment, context.clone(), permit);
                },
                Ok(false) => {},
                Err(e) => {
                    debug!("Message loop broken due to {:?}", e);
                    break;
                },
            }
        }
        // `reply_send` drops here; once every in-flight RPC task has finished, the writer's
        // `recv()` returns None and the connection is torn down.
    });

    let mut batch: Vec<Vec<u8>> = Vec::with_capacity(64);
    let result = loop {
        match reply_recv.recv().await {
            Some(Ok(msg)) => batch.push(msg),
            Some(Err(e)) => {
                debug!("Message handling closed : {:?}", e);
                break Err(e);
            },
            None => break Ok(()),
        }
        let mut pending_err = None;
        while let Ok(next) = reply_recv.try_recv() {
            match next {
                Ok(msg) => batch.push(msg),
                Err(e) => {
                    debug!("Message handling closed : {:?}", e);
                    pending_err = Some(e);
                    break;
                },
            }
        }
        if !batch.is_empty() {
            if let Err(e) = write_batch(&mut write_half, &batch).await {
                error!("Write error {:?}", e);
                break Err(e.into());
            }
            batch.clear();
        }
        if let Some(e) = pending_err {
            break Err(e);
        }
    };
    reader.abort();
    result
}

/// Writes every framed reply in `batch` with as few syscalls as possible.
async fn write_batch(socket: &mut tokio::net::tcp::OwnedWriteHalf, batch: &[Vec<u8>]) -> io::Result<()> {
    if batch.len() == 1 {
        return socket.write_all(&batch[0]).await;
    }
    let mut slices: Vec<IoSlice<'_>> = batch.iter().map(|b| IoSlice::new(b)).collect();
    let mut slices: &mut [IoSlice<'_>] = &mut slices;
    while !slices.is_empty() {
        let n = socket.write_vectored(slices).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write reply batch"));
        }
        IoSlice::advance_slices(&mut slices, n);
    }
    Ok(())
}

#[async_trait]
pub trait NFSTcp: Send + Sync {
    /// Gets the true listening port. Useful if the bound port number is 0
    fn get_listen_port(&self) -> u16;

    /// Gets the true listening IP. Useful on windows when the IP may be random
    fn get_listen_ip(&self) -> IpAddr;

    /// Sets a mount listener. A "true" signal will be sent on a mount
    /// and a "false" will be sent on an unmount
    fn set_mount_listener(&mut self, signal: mpsc::Sender<bool>);

    /// Loops forever and never returns handling all incoming connections.
    async fn handle_forever(&self) -> io::Result<()>;
}

impl<T: NFSFileSystem + Send + Sync + 'static> NFSTcpListener<T> {
    /// Binds to a ipstr of the form [ip address]:port. For instance
    /// "127.0.0.1:12000". fs is an instance of an implementation
    /// of NFSFileSystem.
    pub async fn bind(ipstr: &str, fs: T) -> io::Result<NFSTcpListener<T>> {
        let (ip, port) = ipstr
            .split_once(':')
            .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "IP Address must be of form ip:port"))?;
        let port = port
            .parse::<u16>()
            .map_err(|_| io::Error::new(io::ErrorKind::AddrNotAvailable, "Port not in range 0..=65535"))?;

        let arcfs: Arc<T> = Arc::new(fs);

        if ip == "auto" {
            let mut num_tries_left = 32;

            for try_ip in 1u16.. {
                let ip = generate_host_ip(try_ip);

                let result = NFSTcpListener::bind_internal(&ip, port, arcfs.clone()).await;

                match &result {
                    Err(_) => {
                        if num_tries_left == 0 {
                            return result;
                        } else {
                            num_tries_left -= 1;
                            continue;
                        }
                    },
                    Ok(_) => {
                        return result;
                    },
                }
            }
            unreachable!(); // Does not detect automatically that loop above never terminates.
        } else {
            // Otherwise, try this.
            NFSTcpListener::bind_internal(ip, port, arcfs).await
        }
    }

    async fn bind_internal(ip: &str, port: u16, arcfs: Arc<T>) -> io::Result<NFSTcpListener<T>> {
        let ipstr = format!("{ip}:{port}");
        let listener = TcpListener::bind(&ipstr).await?;
        info!("Listening on {:?}", &ipstr);

        let port = match listener.local_addr().unwrap() {
            SocketAddr::V4(s) => s.port(),
            SocketAddr::V6(s) => s.port(),
        };
        Ok(NFSTcpListener {
            listener,
            port,
            arcfs,
            mount_signal: None,
            export_name: Arc::from("/".to_string()),
            transaction_tracker: Arc::new(TransactionTracker::new(Duration::from_secs(60))),
        })
    }

    /// Sets an optional NFS export name.
    ///
    /// - `export_name`: The desired export name without slashes.
    ///
    /// Example: Name `foo` results in the export path `/foo`.
    /// Default path is `/` if not set.
    pub fn with_export_name<S: AsRef<str>>(&mut self, export_name: S) {
        self.export_name = Arc::new(format!("/{}", export_name.as_ref().trim_end_matches('/').trim_start_matches('/')))
    }
}

#[async_trait]
impl<T: NFSFileSystem + Send + Sync + 'static> NFSTcp for NFSTcpListener<T> {
    /// Gets the true listening port. Useful if the bound port number is 0
    fn get_listen_port(&self) -> u16 {
        let addr = self.listener.local_addr().unwrap();
        addr.port()
    }

    fn get_listen_ip(&self) -> IpAddr {
        let addr = self.listener.local_addr().unwrap();
        addr.ip()
    }

    /// Sets a mount listener. A "true" signal will be sent on a mount
    /// and a "false" will be sent on an unmount
    fn set_mount_listener(&mut self, signal: mpsc::Sender<bool>) {
        self.mount_signal = Some(signal);
    }

    /// Loops forever and never returns handling all incoming connections.
    async fn handle_forever(&self) -> io::Result<()> {
        loop {
            let (socket, _) = self.listener.accept().await?;
            static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);
            let context = RPCContext {
                local_port: self.port,
                client_addr: socket.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "unknown".to_string()),
                conn_id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
                auth: crate::rpc::auth_unix::default(),
                vfs: self.arcfs.clone(),
                mount_signal: self.mount_signal.clone(),
                export_name: self.export_name.clone(),
                transaction_tracker: self.transaction_tracker.clone(),
            };
            info!("Accepting connection from {}", context.client_addr);
            debug!("Accepting socket {:?} {:?}", socket, context);
            tokio::spawn(async move {
                let _ = process_socket(socket, context).await;
            });
        }
    }
}
