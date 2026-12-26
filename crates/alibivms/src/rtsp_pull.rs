//! Pulls one RTSP replay through the local proxy and hands ffmpeg a credential-free SDP.
//! The proxy token stays in this process. ffmpeg only sees a local SDP file and UDP ports.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, bail};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{TcpStream, UdpSocket},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::rtsp_proxy::{Message, read_message};

pub struct Pull {
    pub sdp: PathBuf,
    ports: Vec<u16>,
    sockets: Option<Vec<(UdpSocket, UdpSocket)>>,
    reader: Option<BufReader<TcpStream>>,
    session: String,
    url: String,
    cseq: u32,
    channels: HashMap<u8, usize>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Pull {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Connects to `url`, describes and sets up the stream over TCP interleaved, and writes an SDP
/// that points at local UDP ports. Call [`Pull::release_ports`] before ffmpeg binds those ports,
/// then [`Pull::play`] once ffmpeg is listening.
pub async fn start(url: &str, dir: &Path, cancel: &CancellationToken) -> anyhow::Result<Pull> {
    anyhow::ensure!(!cancel.is_cancelled(), "cancelled");
    let target = url::Url::parse(url).context("proxy url")?;
    let host = target.host_str().context("proxy host")?;
    let port = target.port().unwrap_or(554);
    let stream = timeout(Duration::from_secs(10), TcpStream::connect((host, port)))
        .await
        .context("proxy connect timeout")??;
    let mut reader = BufReader::new(stream);
    let mut cseq = 1u32;
    let describe = request(
        &mut reader,
        "DESCRIBE",
        url,
        cseq,
        None,
        "Accept: application/sdp\r\n",
    )
    .await?;
    cseq += 1;
    anyhow::ensure!(
        describe.status == 200,
        "DESCRIBE failed: {}",
        describe.status
    );
    let sdp = String::from_utf8_lossy(&describe.body).into_owned();
    let tracks = tracks(&sdp)?;
    anyhow::ensure!(!tracks.is_empty(), "DESCRIBE returned no media tracks");

    let mut sockets = Vec::new();
    let mut ports = Vec::new();
    for _ in &tracks {
        let (rtp, rtcp, port) = bind_pair().await?;
        ports.push(port);
        sockets.push((rtp, rtcp));
    }

    let mut session = None;
    let mut channels = HashMap::new();
    for (i, track) in tracks.iter().enumerate() {
        let control = control_url(url, &describe, track);
        let interleaved = (i * 2) as u8;
        let transport = format!(
            "Transport: RTP/AVP/TCP;unicast;interleaved={}-{}\r\n",
            interleaved,
            interleaved + 1
        );
        let reply = request(
            &mut reader,
            "SETUP",
            &control,
            cseq,
            session.as_deref(),
            &transport,
        )
        .await?;
        cseq += 1;
        anyhow::ensure!(reply.status == 200, "SETUP failed: {}", reply.status);
        if session.is_none() {
            session = reply
                .header("Session")
                .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());
        }
        let channel = reply
            .header("Transport")
            .and_then(interleaved_channel)
            .unwrap_or(interleaved);
        channels.insert(channel, i);
    }
    let session = session.context("SETUP returned no session")?;

    let sdp_path = dir.join("pull.sdp");
    std::fs::write(&sdp_path, rewrite_sdp(&sdp, &ports))?;
    crate::config::restrict_file(&sdp_path);

    Ok(Pull {
        sdp: sdp_path,
        ports,
        sockets: Some(sockets),
        reader: Some(reader),
        session,
        url: url.to_string(),
        cseq,
        channels,
        task: None,
    })
}

impl Pull {
    /// Drops the reserved UDP sockets so ffmpeg can bind the ports named in the SDP.
    pub fn release_ports(&mut self) {
        self.sockets = None;
    }

    /// Starts playback and forwards interleaved RTP to the local UDP ports.
    pub async fn play(&mut self, cancel: &CancellationToken) -> anyhow::Result<()> {
        let mut reader = self.reader.take().context("RTSP session already started")?;
        let play = request(
            &mut reader,
            "PLAY",
            &self.url,
            self.cseq,
            Some(&self.session),
            "Range: npt=0.000-\r\n",
        )
        .await?;
        anyhow::ensure!(play.status == 200, "PLAY failed: {}", play.status);
        self.cseq += 1;
        let ports = self.ports.clone();
        let channels = self.channels.clone();
        let cancel = cancel.clone();
        self.task = Some(tokio::spawn(async move {
            let rtp = match UdpSocket::bind("127.0.0.1:0").await {
                Ok(s) => s,
                Err(_) => return,
            };
            let rtcp = match UdpSocket::bind("127.0.0.1:0").await {
                Ok(s) => s,
                Err(_) => return,
            };
            loop {
                let msg = tokio::select! {
                    _ = cancel.cancelled() => break,
                    msg = read_message(&mut reader) => msg,
                };
                let Ok(Some(Message::Data(frame))) = msg else {
                    break;
                };
                if frame.len() < 4 {
                    continue;
                }
                let channel = frame[1];
                let Some(&track) = channels.get(&(channel & !1)) else {
                    continue;
                };
                let dest = SocketAddr::from((
                    [127, 0, 0, 1],
                    if channel % 2 == 0 {
                        ports[track]
                    } else {
                        ports[track] + 1
                    },
                ));
                let sock = if channel % 2 == 0 { &rtp } else { &rtcp };
                let _ = sock.send_to(&frame[4..], dest).await;
            }
        }));
        Ok(())
    }
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then_some(v.trim())
        })
    }
}

async fn request(
    reader: &mut BufReader<TcpStream>,
    method: &str,
    url: &str,
    cseq: u32,
    session: Option<&str>,
    extra: &str,
) -> anyhow::Result<Reply> {
    let mut req =
        format!("{method} {url} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: AlibiVMS\r\n{extra}");
    if let Some(session) = session {
        req.push_str(&format!("Session: {session}\r\n"));
    }
    req.push_str("\r\n");
    reader.get_mut().write_all(req.as_bytes()).await?;
    let msg = timeout(Duration::from_secs(15), read_message(reader))
        .await
        .context("RTSP reply timeout")??
        .context("RTSP connection closed")?;
    match msg {
        Message::Text { head, body } => {
            let status = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            Ok(Reply {
                status,
                head,
                body: body.to_vec(),
            })
        }
        Message::Data(_) => bail!("RTSP reply was not a response"),
    }
}

struct Track {
    control: String,
}

fn tracks(sdp: &str) -> anyhow::Result<Vec<Track>> {
    let mut out = Vec::new();
    let mut control = None;
    let mut in_media = false;
    for line in sdp.lines() {
        if line.starts_with("m=") {
            if in_media {
                out.push(Track {
                    control: control.take().unwrap_or_else(|| "*".into()),
                });
            }
            in_media = true;
            control = None;
        } else if in_media && let Some(v) = line.strip_prefix("a=control:") {
            control = Some(v.trim().to_string());
        }
    }
    if in_media {
        out.push(Track {
            control: control.unwrap_or_else(|| "*".into()),
        });
    }
    Ok(out)
}

fn control_url(base: &str, describe: &Reply, track: &Track) -> String {
    if track.control.starts_with("rtsp://") {
        return track.control.clone();
    }
    let base = describe
        .header("Content-Base")
        .unwrap_or(base)
        .trim_end_matches('/');
    if track.control == "*" {
        base.to_string()
    } else {
        format!("{base}/{}", track.control.trim_start_matches('/'))
    }
}

fn interleaved_channel(transport: &str) -> Option<u8> {
    transport.split(';').find_map(|part| {
        let part = part.trim();
        part.strip_prefix("interleaved=")?
            .split('-')
            .next()?
            .parse()
            .ok()
    })
}

async fn bind_pair() -> anyhow::Result<(UdpSocket, UdpSocket, u16)> {
    for _ in 0..32 {
        let rtp = UdpSocket::bind("127.0.0.1:0").await?;
        let port = rtp.local_addr()?.port();
        if port == u16::MAX || port % 2 == 1 {
            continue;
        }
        if let Ok(rtcp) = UdpSocket::bind(("127.0.0.1", port + 1)).await {
            return Ok((rtp, rtcp, port));
        }
    }
    bail!("no free local UDP port pair")
}

/// Points the SDP at the local UDP ports ffmpeg should listen on.
pub fn rewrite_sdp(sdp: &str, ports: &[u16]) -> String {
    let mut port = ports.iter();
    let mut out = String::new();
    for line in sdp.lines() {
        if line.starts_with("c=") {
            out.push_str("c=IN IP4 127.0.0.1\r\n");
        } else if let Some(rest) = line.strip_prefix("m=") {
            let mut parts = rest.split_whitespace();
            let media = parts.next().unwrap_or("video");
            let _old = parts.next();
            let proto = parts.next().unwrap_or("RTP/AVP");
            let fmts: Vec<_> = parts.collect();
            let p = port.next().copied().unwrap_or(0);
            out.push_str(&format!("m={media} {p} {proto} {}\r\n", fmts.join(" ")));
        } else {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdp_points_at_local_ports() {
        let sdp = "v=0\r\nc=IN IP4 10.9.0.2\r\nm=video 0 RTP/AVP 96\r\na=control:track1\r\nm=audio 0 RTP/AVP 8\r\na=control:track2\r\n";
        let out = rewrite_sdp(sdp, &[40000, 40002]);
        assert!(out.contains("c=IN IP4 127.0.0.1"));
        assert!(out.contains("m=video 40000 RTP/AVP 96"));
        assert!(out.contains("m=audio 40002 RTP/AVP 8"));
        assert!(!out.contains("10.9.0.2"));
    }

    #[test]
    fn setup_transport_names_the_rtp_channel() {
        assert_eq!(
            interleaved_channel("RTP/AVP/TCP;unicast;interleaved=2-3"),
            Some(2)
        );
        assert_eq!(
            interleaved_channel("RTP/AVP/TCP;unicast;interleaved=0-1;ssrc=1"),
            Some(0)
        );
        assert_eq!(
            interleaved_channel("RTP/AVP;unicast;client_port=40000-40001"),
            None
        );
    }
}
