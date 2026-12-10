//! Rate limits: token buckets, and a socket whose writes wait for the buckets of its environment and its player.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll, ready},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::{Instant, Sleep, sleep_until},
};

/// The most a write waits to send at once, so a slow bucket still sends in steady pieces.
const PIECE: u64 = 16 * 1024;

/// Refills at `rate` tokens a second, holding at most a second's worth. Takes may overdraw it, which later takes repay.
pub(super) struct Bucket {
    per_second: u64,
    rate: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    pub fn new(rate: u64) -> Self {
        #[expect(clippy::cast_precision_loss, reason = "rates are far below 2^52")]
        let tokens = rate as f64;
        Self { per_second: rate, rate: tokens, tokens, at: Instant::now() }
    }

    pub fn shared(rate: u64) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::new(rate)))
    }

    /// Takes one token if there is one.
    pub fn try_take(&mut self) -> bool {
        self.refill();
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }

    /// Whole tokens there are now.
    fn available(&mut self) -> u64 {
        self.refill();
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to a nonnegative u64")]
        let tokens = self.tokens.max(0.0) as u64;
        tokens
    }

    fn take(&mut self, amount: usize) {
        #[expect(clippy::cast_precision_loss, reason = "writes are far below 2^52 bytes")]
        let amount = amount as f64;
        self.tokens -= amount;
    }

    /// When `amount` tokens will be there.
    fn ready_at(&self, amount: u64) -> Instant {
        #[expect(clippy::cast_precision_loss, reason = "amounts are far below 2^52")]
        let missing = (amount as f64 - self.tokens).max(0.0);
        self.at + Duration::from_secs_f64(missing / self.rate.max(1.0))
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.rate);
        self.at = now;
    }
}

/// A stream whose writes stay within every bucket it's given, in bytes.
pub(super) struct Metered<S> {
    inner: S,
    buckets: Vec<Arc<Mutex<Bucket>>>,
    wait: Option<Pin<Box<Sleep>>>,
}

impl<S> Metered<S> {
    pub fn new(inner: S) -> Self {
        Self { inner, buckets: Vec::new(), wait: None }
    }

    /// Limits later writes by `bucket` too.
    pub fn limit(&mut self, bucket: Arc<Mutex<Bucket>>) {
        self.buckets.push(bucket);
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Metered<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Metered<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if self.buckets.is_empty() || buf.is_empty() {
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        }
        if let Some(wait) = &mut self.wait {
            ready!(wait.as_mut().poll(cx));
            self.wait = None;
        }
        let wanted = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        let mut allowed = wanted;
        let mut ready_at = Instant::now();
        for bucket in &self.buckets {
            let mut bucket = bucket.lock().unwrap_or_else(PoisonError::into_inner);
            let available = bucket.available();
            allowed = allowed.min(available);
            if available == 0 {
                ready_at = ready_at.max(bucket.ready_at(wanted.min(PIECE).min(bucket.per_second).max(1)));
            }
        }
        if allowed == 0 {
            let mut wait = Box::pin(sleep_until(ready_at));
            // A sleep already due completes at once; the write then tries again.
            if wait.as_mut().poll(cx).is_ready() {
                cx.waker().wake_by_ref();
            } else {
                self.wait = Some(wait);
            }
            return Poll::Pending;
        }
        let allowed = usize::try_from(allowed).unwrap_or(buf.len());
        let written = ready!(Pin::new(&mut self.inner).poll_write(cx, &buf[..allowed]))?;
        for bucket in &self.buckets {
            bucket.lock().unwrap_or_else(PoisonError::into_inner).take(written);
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn writes_wait_for_the_slowest_bucket() {
        let (client, mut server) = tokio::io::duplex(1 << 20);
        let mut metered = Metered::new(client);
        metered.limit(Bucket::shared(1 << 20));
        metered.limit(Bucket::shared(1000));
        let started = Instant::now();
        let writing = tokio::spawn(async move {
            metered.write_all(&[0; 3000]).await.unwrap();
            metered.shutdown().await.unwrap();
        });
        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        writing.await.unwrap();
        assert_eq!(received.len(), 3000);
        // A second's burst, then two more seconds at the rate.
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn logins_take_whole_tokens_within_the_rate() {
        let mut bucket = Bucket::new(2);
        assert!(bucket.try_take() && bucket.try_take() && !bucket.try_take());
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(bucket.try_take() && !bucket.try_take());
    }
}
