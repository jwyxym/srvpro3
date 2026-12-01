use super::super::{Output, TIMEOUT};
use anyhow::{Result, bail, ensure};
use futures::SinkExt;
use tokio::{sync::{mpsc, watch}, time::{Duration, Instant, timeout}};

// UDP 扩展消息，两个方向使用相同编号；消息体只有一个 opcode。
pub const CTOS_PING: u8 = 0xF0;
pub const CTOS_PONG: u8 = 0xF1;
pub const STOC_PING: u8 = 0xF0;
pub const STOC_PONG: u8 = 0xF1;
pub const INTERVAL: Duration = Duration::from_secs(5);
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
pub const CLIENT_PING_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Probe {
	requests: mpsc::Sender<watch::Sender<bool>>,
	in_flight: Option<watch::Receiver<bool>>,
}

impl Probe {
	pub fn channel() -> (Self, mpsc::Receiver<watch::Sender<bool>>) {
		let (requests, receiver): (mpsc::Sender<watch::Sender<bool>>, mpsc::Receiver<watch::Sender<bool>>) = mpsc::channel(1);
		(Self { requests, in_flight: None }, receiver)
	}

	pub fn request(&mut self) -> Option<watch::Receiver<bool>> {
		// 并发重试共享一次探测，不重发 PING，也不延长旧连接的应答期限。
		if let Some(reply) = &self.in_flight
			&& !*reply.borrow() && reply.has_changed().is_ok()
		{
			return Some(reply.clone());
		}
		let (sender, reply): (watch::Sender<bool>, watch::Receiver<bool>) = watch::channel(false);
		self.requests.try_send(sender).ok()?;
		self.in_flight = Some(reply.clone());
		Some(reply)
	}
}

struct PendingProbe {
	reply: watch::Sender<bool>,
	deadline: Instant,
}

enum Phase {
	WaitPong,
	WaitPing,
	SendPing,
}

pub struct Heartbeat {
	phase: Phase,
	deadline: Instant,
	probe: Option<PendingProbe>,
}

impl Heartbeat {
	pub async fn start(output: &mut Output) -> Result<Self> {
		timeout(TIMEOUT, output.send(vec![STOC_PING])).await??;
		Ok(Self { phase: Phase::WaitPong, deadline: Instant::now() + RESPONSE_TIMEOUT, probe: None })
	}

	pub fn deadline(&self) -> Instant {
		self.probe.as_ref().map_or(self.deadline, |probe: &PendingProbe| self.deadline.min(probe.deadline))
	}

	pub async fn probe(&mut self, reply: watch::Sender<bool>, output: &mut Output) -> Result<()> {
		let deadline: Instant = match self.phase {
			Phase::WaitPong => self.deadline,
			Phase::SendPing => {
				self.send_ping(output).await?;
				self.deadline
			}
			Phase::WaitPing => {
				// 单独探测应答，不改客户端定期发 PING 的阶段或截止时间。
				timeout(TIMEOUT, output.send(vec![STOC_PING])).await??;
				Instant::now() + RESPONSE_TIMEOUT
			}
		};
		self.probe = Some(PendingProbe { reply, deadline });
		Ok(())
	}

	async fn send_ping(&mut self, output: &mut Output) -> Result<()> {
		timeout(TIMEOUT, output.send(vec![STOC_PING])).await??;
		self.phase = Phase::WaitPong;
		self.deadline = Instant::now() + RESPONSE_TIMEOUT;
		Ok(())
	}

	pub async fn receive(&mut self, frame: &[u8], output: &mut Output) -> Result<bool> {
		let Some(&opcode) = frame.first() else { return Ok(false) };
		if !matches!(opcode, CTOS_PING | CTOS_PONG) { return Ok(false); }
		ensure!(frame.len() == 1, "UDP心跳消息不能携带额外数据");
		if opcode == CTOS_PONG {
			if let Some(probe) = self.probe.take() {
				let _ = probe.reply.send(true);
			}
			if matches!(self.phase, Phase::WaitPong) {
				self.phase = Phase::WaitPing;
				self.deadline = Instant::now() + CLIENT_PING_TIMEOUT;
			}
		} else {
			timeout(TIMEOUT, output.send(vec![STOC_PONG])).await??;
			if matches!(self.phase, Phase::WaitPing) {
				self.phase = Phase::SendPing;
				self.deadline = Instant::now() + INTERVAL;
			}
		}
		// 额外 PING 仍会回复，但重复或乱序心跳不能延长当前等待期限。
		Ok(true)
	}

	pub async fn tick(&mut self, output: &mut Output) -> Result<()> {
		let now: Instant = Instant::now();
		if self.probe.as_ref().is_some_and(|probe: &PendingProbe| probe.deadline <= now) {
			bail!("UDP 重复进房探测超时：未收到 CTOS.PONG");
		}
		if self.deadline > now { return Ok(()); }

		match self.phase {
			Phase::SendPing => self.send_ping(output).await?,
			Phase::WaitPong => bail!("UDP心跳超时：未收到CTOS.PONG"),
			Phase::WaitPing => bail!("UDP心跳超时：未收到CTOS.PING"),
		}
		Ok(())
	}
}
