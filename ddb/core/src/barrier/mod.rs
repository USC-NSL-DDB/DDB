//! The private Unix socket is an explicit automation grant. Only its current
//! owner may schedule work on the backend's configured participants.
mod session;
mod state;
mod wire;

use crate::shutdown::ShutdownCtrl;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use session::Session;
use state::Command;
use std::{
    net::SocketAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::Arc,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::{sleep_until, timeout},
};
use wire::{Peers, IO_TIMEOUT};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Coordination {
    socket: PathBuf,
    token_file: PathBuf,
    endpoints: Vec<SocketAddr>,
}

pub(crate) fn start(config: Coordination, shutdown: Arc<ShutdownCtrl>) -> Result<()> {
    ensure!(
        config.socket.is_absolute() && config.token_file.is_absolute(),
        "coordination requires absolute paths"
    );
    let parent = config
        .socket
        .parent()
        .context("missing coordination directory")?
        .metadata()?;
    let file = config.token_file.metadata()?;
    ensure!(
        parent.is_dir()
            && parent.mode() & 0o077 == 0
            && file.is_file()
            && file.mode() & 0o077 == 0
            && file.uid() == parent.uid()
            && file.len() <= 4097,
        "coordination requires a private directory and token file"
    );
    let token = std::fs::read_to_string(&config.token_file)?;
    let listener = UnixListener::bind(&config.socket)?;
    std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(0o600))?;
    tokio::spawn(async move {
        let mut owner = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _=shutdown.wait_for_exit()=>break,
                _=owner.join_next(),if !owner.is_empty()=>{},
                result=listener.accept()=>{
                    let Ok((socket,_))=result else{break};
                    if !owner.is_empty()||!socket.peer_cred().is_ok_and(|cred|cred.uid()==parent.uid()){continue}
                    let token=token.clone();
                    let endpoints=config.endpoints.clone();
                    owner.spawn(async move{
                        if let Err(error)=serve(socket,endpoints,token.trim_end()).await{
                            tracing::debug!(%error,"coordination owner disconnected");
                        }
                    });
                }
            }
        }
        owner.shutdown().await;
        let _ = std::fs::remove_file(config.socket);
    });
    Ok(())
}

async fn reply(socket: &mut tokio::net::unix::OwnedWriteHalf, value: Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    ensure!(
        bytes.len() <= 4 * 1024 * 1024,
        "coordination response too large"
    );
    timeout(IO_TIMEOUT, socket.write_all(&bytes)).await??;
    Ok(())
}

async fn serve(socket: UnixStream, endpoints: Vec<SocketAddr>, token: &str) -> Result<()> {
    let peers = Peers::connect(endpoints, token).await?;
    let mut session = Session::new(peers);
    let (reader, mut writer) = socket.into_split();
    let mut reader = BufReader::new(reader);
    let targets: Vec<_> = session.peers.targets.values().collect();
    reply(&mut writer, json!({"ok":true,"targets":targets})).await?;
    loop {
        // Preserve partial command bytes across deliveries and expiry ticks.
        let next = wire::read_frame::<Value>(&mut reader);
        tokio::pin!(next);
        let value = loop {
            let deadline = session.deadline();
            tokio::select! {
                _=async{if let Some(t)=deadline{sleep_until(t).await;}},if deadline.is_some()=>session.expire().await,
                Some(delivery)=session.peers.inbox.recv()=>session.receive(delivery).await,
                command=&mut next=>break command?,
            }
        };
        let result =
            match serde_json::from_value::<Command>(value).context("invalid barrier command") {
                Ok(command) => session.execute(command).await,
                Err(error) => Err(error),
            };
        let response = match result {
            Ok(mut status) => {
                status["ok"] = json!(true);
                status
            }
            Err(error) => json!({"ok":false,"error":error.to_string()}),
        };
        reply(&mut writer, response).await?;
    }
}
