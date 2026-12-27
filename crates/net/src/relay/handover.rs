use super::*;
pub(super) struct Handover {
    pub(super) handle: Box<dyn Attached>,
    pub(super) stack_first: bool,
    /// Upload and download the copy path moved before the stack took the socket.
    pub(super) base: (u64, u64),
}

/// What an attached connection moved since the last report, as upload and download.
pub(super) fn report(
    handover: &Handover,
    up: &mut Half,
    down: &mut Half,
    meter: &dyn Meter,
) -> bool {
    let (to_socket, from_socket) = handover.handle.moved();
    let (moved_up, moved_down) = if handover.stack_first {
        (to_socket, from_socket)
    } else {
        (from_socket, to_socket)
    };
    let (upload, download) = (handover.base.0 + moved_up, handover.base.1 + moved_down);
    let (new_up, new_down) = (
        upload.saturating_sub(up.total),
        download.saturating_sub(down.total),
    );
    if new_up > 0 {
        meter.on_upload(new_up);
    }
    if new_down > 0 {
        meter.on_reported_download(new_down);
    }
    up.total = upload;
    down.total = download;
    new_up > 0 || new_down > 0
}
pub(super) fn poll_attached(
    cx: &mut Context<'_>,
    handover: &mut Handover,
    up: &mut Half,
    down: &mut Half,
    meter: &dyn Meter,
    first_eof: &mut bool,
    ticker: &mut Option<Pin<Box<Sleep>>>,
) -> Poll<RelayEnd> {
    let done = handover.handle.poll_done(cx);
    report(handover, up, down, meter);
    match done {
        Poll::Ready(Ok(())) => return Poll::Ready(RelayEnd::Eof),
        Poll::Ready(Err(err)) => {
            let handle = &handover.handle;
            let first_failed = if handover.stack_first {
                handle.stack_failed()
            } else {
                handle.socket_failed()
            };
            if first_failed {
                meter.on_first_error();
            } else if handle.other_closed() {
                meter.on_first_closed();
            }
            return Poll::Ready(RelayEnd::Error(err));
        }
        Poll::Pending => {}
    }
    if !*first_eof && handover.handle.half_closed(handover.stack_first) {
        *first_eof = true;
        meter.on_first_eof();
    }
    let tick = ticker.get_or_insert_with(|| Box::pin(sleep(ATTACHED_REPORT)));
    while tick.as_mut().poll(cx).is_ready() {
        tick.as_mut().reset(Instant::now() + ATTACHED_REPORT);
    }
    Poll::Pending
}
