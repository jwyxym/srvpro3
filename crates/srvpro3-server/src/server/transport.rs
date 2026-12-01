pub mod tcp;
pub mod ws;
pub mod udp;

use std::{net::IpAddr, pin::Pin, sync::{Arc, Weak}, time::Duration};
use anyhow::{Context, Result, ensure, Error};
use futures::{Sink, SinkExt, Stream, StreamExt};
use socket2::{SockRef, Socket, TcpKeepalive};
use tokio::{net::{TcpListener, TcpStream}, sync::{mpsc, oneshot, watch}, task::JoinSet, time::timeout};
use tokio_kcp::KcpListener;
use ygopro_data::message::ctos;
use super::handshake::{self, Handshake};

use srvpro3_log::*;

pub type Input = Pin<Box<dyn Stream<Item = Result<Vec<u8>>> + Send>>;
type Output = Pin<Box<dyn Sink<Vec<u8>, Error = anyhow::Error> + Send>>;
const TIMEOUT: Duration = Duration::from_secs(10);
const QUEUE: usize = 64;
const MAX_CLIENTS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
	Tcp,
	Udp,
	Ws,
}

struct TcpProbe {
	socket: Weak<Socket>,
	protocol: Protocol,
}

impl TcpProbe {
	fn accelerate(self) {
		if let Some(socket) = self.socket.upgrade() {
			set_keepalive(&socket, self.protocol, Duration::from_secs(1));
		}
	}
}

fn prepare_keepalive(stream: &TcpStream, protocol: Protocol) -> Option<Arc<Socket>> {
	let socket: SockRef<'_> = SockRef::from(stream);
	set_keepalive(&socket, protocol, Duration::from_secs(5));
	match socket.try_clone() {
		Ok(probe) => Some(Arc::new(probe)),
		Err(error) => {
			warn!("无法为 {protocol:?} 保留 TCP 探测句柄：{error}");
			None
		}
	}
}

// 由内核探测，不向客户端发送游戏协议之外的消息。
fn set_keepalive(socket: &Socket, protocol: Protocol, idle: Duration) {
	let keepalive: TcpKeepalive = TcpKeepalive::new().with_time(idle);
	#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
	let keepalive: TcpKeepalive = keepalive.with_interval(Duration::from_secs(2)).with_retries(3);
	if let Err(error) = socket.set_tcp_keepalive(&keepalive) {
		warn!("设置 {protocol:?} TCP 保活失败：{error}");
	}
}

#[derive(Default)]
pub struct ConnectionProbe {
	tcp: Option<TcpProbe>,
	udp: Option<udp::heartbeat::Probe>,
}

impl ConnectionProbe {
	pub fn request(&mut self) -> Option<watch::Receiver<bool>> {
		if let Some(tcp) = self.tcp.take() { tcp.accelerate(); }
		self.udp.as_mut().and_then(udp::heartbeat::Probe::request)
	}
}

// 没有 PONG 时，由连接关闭和引擎释放座位来决定是否放行。
pub async fn wait_for_probe(reply: Option<watch::Receiver<bool>>) {
	if let Some(mut reply) = reply && reply.wait_for(|received: &bool| *received).await.is_ok() {
		return;
	}
	std::future::pending().await
}

pub struct Connection {
	pub peer_ip: IpAddr,
	pub probe: ConnectionProbe,
	pub protocol: Protocol,
	pub handshake: Handshake,
	pub initial: Vec<ctos::Message>,
	pub incoming: mpsc::Receiver<Vec<u8>>,
	pub outgoing: mpsc::Sender<Vec<u8>>,
	pub close: Option<oneshot::Sender<()>>,
}

pub struct Listeners {
	tcp: Option<TcpListener>,
	ws: Option<TcpListener>,
	udp: Option<KcpListener>,
}

impl Listeners {
	pub async fn bind(
		tcp_port: u16,
		udp_port:u16,
		ws_port: u16,
	) -> Result<Self> {
		let tcp: Option<TcpListener> = if tcp_port == 0 {
			warn!("未启用TCP，如需启用，请修改config.toml的内容");
			None
		} else {
			let listener: TcpListener = TcpListener::bind(("0.0.0.0", tcp_port)).await?;
			info!("TCP服务器启动成功 监听在端口：{}", tcp_port);
			Some(listener)
		};
		let udp: Option<KcpListener> = if udp_port == 0 {
			warn!("未启用UDP，如需启用，请修改config.toml的内容");
			None
		} else {
			let listener: KcpListener = udp::bind(udp_port).await?;
			info!("UDP服务器启动成功 监听在端口：{}", udp_port);
			Some(listener)
		};
		let ws: Option<TcpListener> = if ws_port == 0 {
			warn!("未启用WS，如需启用，请修改config.toml的内容");
			None
		} else {
			let listener: TcpListener = TcpListener::bind(("0.0.0.0", ws_port)).await?;
			info!("WebSocket服务器启动成功 监听在端口：{}", ws_port);
			Some(listener)
		};
		Ok(Self { tcp, ws, udp })
	}

	pub fn start(self, ready: mpsc::Sender<Connection>) -> JoinSet<Result<()>> {
		let mut tasks: JoinSet<Result<(), Error>> = JoinSet::new();
		if let Some(tcp) = self.tcp { tasks.spawn(tcp::listen(tcp, ready.clone())); }
		if let Some(ws) = self.ws { tasks.spawn(ws::listen(ws, ready.clone())); }
		if let Some(udp) = self.udp { tasks.spawn(udp::listen(udp, ready)); }
		tasks
	}
}

async fn session(mut input: Input, mut output: Output, ready: mpsc::Sender<Connection>, idle: Option<Duration>, peer_ip: IpAddr, protocol: Protocol, tcp_socket: Option<Arc<Socket>>) -> Result<()> {
	let (handshake, initial) = timeout(TIMEOUT, handshake::handshake(&mut input)).await
		.context("等待 PlayerInfo 和 JoinGame 超时（10 秒）")?
		.context("业务握手失败")?;
	let (incoming_tx, incoming) = mpsc::channel(QUEUE);
	let (outgoing, mut outgoing_rx) = mpsc::channel(QUEUE);
	let (close, mut close_rx) = oneshot::channel();
	let (udp_probe, mut probe_requests): (Option<udp::heartbeat::Probe>, Option<mpsc::Receiver<watch::Sender<bool>>>) = if protocol == Protocol::Udp {
		let (probe, requests): (udp::heartbeat::Probe, mpsc::Receiver<watch::Sender<bool>>) = udp::heartbeat::Probe::channel();
		(Some(probe), Some(requests))
	} else {
		(None, None)
	};
	let probe: ConnectionProbe = ConnectionProbe {
		tcp: tcp_socket.as_ref().map(|socket: &Arc<Socket>| TcpProbe { socket: Arc::downgrade(socket), protocol }),
		udp: udp_probe,
	};
	timeout(TIMEOUT, ready.send(Connection { peer_ip, probe, protocol, handshake, initial, incoming, outgoing, close: Some(close) })).await
		.context("提交进房请求超时（10 秒）")?
		.context("房间服务接收通道已关闭")?;
	let result: Result<()> = async {
		let mut heartbeat = if protocol == Protocol::Udp {
			Some(udp::heartbeat::Heartbeat::start(&mut output).await?)
		} else { None };
		let mut accepting_input = true;
		let mut close_observed = false;
		let mut leave_deadline = None;
		loop {
			if let Some(heartbeat) = heartbeat.as_mut() {
				if heartbeat.deadline() <= tokio::time::Instant::now() { heartbeat.tick(&mut output).await?; }
			}
			// 绝对截止时间不随其他业务包重置。
			let heartbeat_deadline: Option<tokio::time::Instant> = heartbeat.as_ref().map(udp::heartbeat::Heartbeat::deadline).or(leave_deadline);
			tokio::select! {
				close = &mut close_rx, if !close_observed => {
					close_observed = true;
					if close.is_ok() {
						while let Ok(frame) = outgoing_rx.try_recv() {
							timeout(TIMEOUT, output.send(frame)).await??;
						}
						break;
					}
				}
				_ = async {
					match heartbeat_deadline {
						Some(deadline) => tokio::time::sleep_until(deadline).await,
						None => std::future::pending().await,
					}
				} => {
					if let Some(heartbeat) = heartbeat.as_mut() { heartbeat.tick(&mut output).await?; } else { break; }
				}
				reply = async { probe_requests.as_mut().unwrap().recv().await }, if heartbeat.is_some() && probe_requests.is_some() => {
					if let Some(reply) = reply {
						heartbeat.as_mut().unwrap().probe(reply, &mut output).await?;
					} else {
						probe_requests = None;
					}
				}
				frame = async {
					if let Some(duration) = idle {
						timeout(duration, input.next()).await.map_err(Error::from)
					} else {
						Ok(input.next().await)
					}
				}, if accepting_input => {
					let Some(frame) = frame? else { break; };
					let frame = frame?;
					let udp_leave = protocol == Protocol::Udp
						&& frame.as_slice() == [u8::from(ctos::MessageType::LeaveGame)];
					if let Some(heartbeat) = heartbeat.as_mut() {
						if heartbeat.receive(&frame, &mut output).await? { continue; }
					}
					match incoming_tx.try_send(frame) {
						Ok(()) => {}
						Err(mpsc::error::TrySendError::Closed(_)) => accepting_input = false,
						Err(error) => return Err(error.into()),
					}
					if udp_leave {
						// 停止心跳和收包，但继续发送房间返回的 STOC.LEAVE_GAME。
						// 不能在这里等待 incoming 关闭，否则确认消息会滞留发送队列。
						accepting_input = false;
						heartbeat = None;
						leave_deadline = Some(tokio::time::Instant::now() + TIMEOUT);
					}
				}
				frame = outgoing_rx.recv() => {
					let Some(frame) = frame else { break; };
					timeout(TIMEOUT, output.send(frame)).await??;
				}
				_ = incoming_tx.closed(), if accepting_input => accepting_input = false,
			}
		}
		Ok(())
	}.await;
	drop(tcp_socket);
	drop(incoming_tx);
	// Sink 发送失败或超时后不能继续轮询；sink_map_err 的错误映射只允许消费一次。
	// 异常退出直接释放传输，正常退出才完成 close 握手。
	if result.is_ok() { let _ = timeout(TIMEOUT, output.close()).await; }
	result
}

fn packet(body: Vec<u8>) -> Result<Vec<u8>> {
	ensure!(!body.is_empty() && body.len() <= u16::MAX as usize, "无效的消息长度");
	let mut bytes: Vec<u8> = Vec::with_capacity(body.len() + 2);
	bytes.extend_from_slice(&(body.len() as u16).to_le_bytes());
	bytes.extend_from_slice(&body);
	Ok(bytes)
}

fn unpack(mut bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
	let mut frames = Vec::new();
	while !bytes.is_empty() {
		ensure!(bytes.len() >= 2, "缺少消息长度头");
		let len: usize = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
		ensure!(len > 0 && bytes.len() >= len + 2, "业务包不完整");
		frames.push(bytes[2..len + 2].to_vec());
		bytes = &bytes[len + 2..];
	}
	Ok(frames)
}
