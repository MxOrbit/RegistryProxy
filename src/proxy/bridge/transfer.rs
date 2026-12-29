use std::{task::Poll, time::Duration};

use axum::body::Bytes;
use futures_util::{Stream, StreamExt, stream};
use tokio::time::{Instant, sleep};

pub(super) const WINDOW: Duration = Duration::from_secs(15);
pub(super) const DIAGNOSTIC_RATE: u32 = 256 * 1024;

/// Count only time spent asking the upstream for data. A slow client or a busy
/// cache writer can leave the stream unpolled for an arbitrary amount of time.
pub(super) fn observe<S, E>(
    mut body: S,
    bytes_per_second: u32,
    report: impl FnOnce(u64),
) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    let quota = u64::from(bytes_per_second) * WINDOW.as_secs();
    let mut report = Some(report);
    let mut remaining = WINDOW;
    let mut bytes = 0;
    let mut timer = None;
    stream::poll_fn(move |cx| {
        let item = body.poll_next_unpin(cx);
        if report.is_none() {
            return item;
        }
        // Immediately available chunks need neither a clock read nor a timer.
        if item.is_pending() && timer.is_none() {
            timer = Some(Box::pin(sleep(remaining)));
        }
        if let Some(deadline) = timer.as_mut() {
            // A late wakeup can deliver the deadline and the next chunk together.
            // Account for the wait before giving that chunk credit.
            if deadline.as_mut().poll(cx).is_ready() {
                timer = None;
                if let Some(report) = report.take() {
                    report(bytes);
                }
                return item;
            }
            if item.is_ready() {
                remaining = deadline
                    .deadline()
                    .saturating_duration_since(Instant::now());
                timer = None;
            }
        }
        if let Poll::Ready(Some(Ok(chunk))) = &item {
            bytes += chunk.len() as u64;
            if bytes >= quota {
                bytes = 0;
                remaining = WINDOW;
            }
        }
        item
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::pin_mut;
    use tokio::{sync::mpsc, time::advance};

    #[tokio::test(start_paused = true)]
    async fn slow_read_reports_once_and_keeps_the_original_stream() {
        let (send, mut recv) = mpsc::unbounded_channel();
        let (report, mut reports) = mpsc::unbounded_channel();
        let body = stream::poll_fn(|cx| recv.poll_recv(cx));
        let watched = observe(body, 1, |bytes| report.send(bytes).unwrap());
        pin_mut!(watched);

        send.send(Ok::<_, ()>(Bytes::from_static(b"12345")))
            .unwrap();
        assert_eq!(watched.next().await.unwrap().unwrap().len(), 5);
        advance(WINDOW * 2).await;
        assert!(reports.try_recv().is_err());

        let read = watched.next();
        pin_mut!(read);
        assert!(futures_util::poll!(&mut read).is_pending());
        assert!(reports.try_recv().is_err());
        advance(WINDOW).await;
        assert!(futures_util::poll!(&mut read).is_pending());
        assert_eq!(reports.try_recv().unwrap(), 5);
        send.send(Ok(Bytes::from_static(b"next"))).unwrap();
        assert_eq!(read.await.unwrap().unwrap(), "next");
        send.send(Err(())).unwrap();
        assert_eq!(watched.next().await, Some(Err(())));
        drop(send);
        assert_eq!(watched.next().await, None);
        assert!(reports.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn late_chunk_does_not_hide_an_elapsed_deadline() {
        let (send, mut recv) = mpsc::unbounded_channel();
        let (report, mut reports) = mpsc::unbounded_channel();
        let body = stream::poll_fn(|cx| recv.poll_recv(cx));
        let mut watched = observe(body, 1, |bytes| report.send(bytes).unwrap());
        let mut read = watched.next();
        assert!(futures_util::poll!(&mut read).is_pending());
        advance(WINDOW + Duration::from_secs(1)).await;
        send.send(Ok::<_, ()>(Bytes::from_static(b"enough for a quota")))
            .unwrap();
        assert_eq!(read.await.unwrap().unwrap(), "enough for a quota");
        assert_eq!(reports.try_recv().unwrap(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn timely_data_resets_the_window_but_trickling_bytes_do_not() {
        let (report, mut reports) = mpsc::unbounded_channel();
        let chunks = stream::iter([(14, 15), (8, 1), (8, 1)]).then(|(seconds, size)| async move {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            Ok::<_, ()>(Bytes::from(vec![0; size]))
        });
        pin_mut!(chunks);
        let watched = observe(chunks, 1, |bytes| report.send(bytes).unwrap());
        pin_mut!(watched);
        assert_eq!(watched.next().await.unwrap().unwrap().len(), 15);
        assert_eq!(watched.next().await.unwrap().unwrap().len(), 1);
        assert!(reports.try_recv().is_err());
        assert_eq!(watched.next().await.unwrap().unwrap().len(), 1);
        assert_eq!(reports.try_recv().unwrap(), 1);
        assert_eq!(watched.next().await, None);
    }
}
