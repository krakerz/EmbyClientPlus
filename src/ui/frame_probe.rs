//! Opt-in frame timing around page slides (`EMBYCLIENTPLUS_FRAME_PROBE=1`,
//! log target `frame_probe`). Every entry point is one static check when off.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, glib};

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("EMBYCLIENTPLUS_FRAME_PROBE").is_some_and(|v| v == "1"));

/// Used when the frame clock doesn't know the refresh rate (60 Hz).
const FALLBACK_REFRESH_US: u64 = 16_667;

pub fn enabled() -> bool {
    *ENABLED
}

thread_local! {
    static PROBE: RefCell<Probe> = RefCell::default();
}

#[derive(Default)]
struct Probe {
    slide: Option<Slide>,
    last_end: Option<Instant>,
    /// Title of the page the last finished slide brought in.
    last_title: Option<String>,
    frame: Stamps,
    refresh_us: u64,
}

struct Slide {
    from: Option<String>,
    to: String,
    page: glib::WeakRef<adw::NavigationPage>,
    start: Instant,
    first_frame: Option<Duration>,
    intervals_us: Vec<u64>,
}

/// The current frame's phase stamps.
#[derive(Default)]
struct Stamps {
    before_paint: Option<Instant>,
    prev_before_paint: Option<Instant>,
    layout: Option<Instant>,
    paint: Option<Instant>,
    after_paint: Option<Instant>,
    /// Previous after-paint → this before-paint: the main loop's own work.
    gap: Option<Duration>,
}

#[derive(Clone, Copy)]
enum End {
    Shown,
    Cancelled,
    Superseded,
}

#[derive(Debug, PartialEq)]
struct Summary {
    frames: usize,
    max_us: u64,
    p95_us: u64,
    slow: usize,
}

/// Hooks the frame clock of `nav`'s window; again after a re-realize.
pub fn attach(nav: &adw::NavigationView) {
    if !enabled() {
        return;
    }
    type Hooked = Rc<RefCell<Option<(gdk::FrameClock, Vec<glib::SignalHandlerId>)>>>;
    let hooked = Hooked::default();
    let hook = {
        let hooked = hooked.clone();
        move |nav: &adw::NavigationView| {
            let Some(clock) = nav.frame_clock() else {
                return;
            };
            let ids = vec![
                clock.connect_before_paint(|_| before_paint()),
                clock.connect_layout(|_| stamp(|frame| &mut frame.layout)),
                clock.connect_paint(|_| stamp(|frame| &mut frame.paint)),
                clock.connect_after_paint(after_paint),
            ];
            if let Some((old, ids)) = hooked.replace(Some((clock, ids))) {
                for id in ids {
                    old.disconnect(id);
                }
            }
        }
    };
    if nav.is_realized() {
        hook(nav);
    }
    nav.connect_realize(hook);
    nav.connect_unrealize(move |_| {
        if let Some((clock, ids)) = hooked.take() {
            for id in ids {
                clock.disconnect(id);
            }
        }
    });
}

/// `page` starts sliding in (its `showing`).
pub fn slide_started(page: &adw::NavigationPage) {
    if !enabled() {
        return;
    }
    PROBE.with_borrow_mut(|probe| {
        if let Some(open) = probe.slide.take() {
            log_slide(&open, End::Superseded, probe.refresh_us);
        }
        probe.slide = Some(Slide {
            from: probe.last_title.clone(),
            to: page.title().to_string(),
            page: page.downgrade(),
            start: Instant::now(),
            first_frame: None,
            intervals_us: Vec::new(),
        });
    });
}

/// `page`'s `shown` (`cancelled` false) or `hidden` (true); other pages than
/// the one sliding in are ignored.
pub fn slide_ended(page: &adw::NavigationPage, cancelled: bool) {
    if !enabled() {
        return;
    }
    PROBE.with_borrow_mut(|probe| {
        let ours = probe
            .slide
            .as_ref()
            .is_some_and(|slide| slide.page.upgrade().as_ref() == Some(page));
        let Some(slide) = probe.slide.take_if(|_| ours) else {
            return;
        };
        let end = if cancelled {
            End::Cancelled
        } else {
            End::Shown
        };
        log_slide(&slide, end, probe.refresh_us);
        probe.last_end = Some(Instant::now());
        if !cancelled {
            probe.last_title = Some(slide.to);
        }
    });
}

/// Times a piece of work and logs it, relative to the slide, when dropped.
pub fn note(label: &'static str) -> Option<Note> {
    enabled().then(|| Note {
        label,
        start: Instant::now(),
    })
}

#[must_use = "a Note logs when it's dropped"]
pub struct Note {
    label: &'static str,
    start: Instant,
}

impl Drop for Note {
    fn drop(&mut self) {
        let took = self.start.elapsed();
        let offset = PROBE
            .try_with(|probe| {
                let probe = probe.borrow();
                if let Some(slide) = &probe.slide {
                    let into = self.start.saturating_duration_since(slide.start);
                    format!("+{:.1} ms into slide", ms(into))
                } else if let Some(end) = probe.last_end {
                    let after = self.start.saturating_duration_since(end);
                    format!("{:.1} ms after slide end", ms(after))
                } else {
                    "no slide".to_owned()
                }
            })
            .unwrap_or_else(|_| "no slide".to_owned());
        tracing::info!(target: "frame_probe", "{}: {:.1} ms, {offset}", self.label, ms(took));
    }
}

fn before_paint() {
    PROBE.with_borrow_mut(|probe| {
        let now = Instant::now();
        let frame = &mut probe.frame;
        frame.gap = frame.after_paint.map(|end| now - end);
        frame.prev_before_paint = frame.before_paint.replace(now);
        frame.layout = None;
        frame.paint = None;
    });
}

/// GTK's own handlers for a phase run before ours, so this marks its end.
fn stamp(field: impl FnOnce(&mut Stamps) -> &mut Option<Instant>) {
    PROBE.with_borrow_mut(|probe| *field(&mut probe.frame) = Some(Instant::now()));
}

fn after_paint(clock: &gdk::FrameClock) {
    let refresh_us = refresh_us(clock);
    PROBE.with_borrow_mut(|probe| {
        let now = Instant::now();
        probe.refresh_us = refresh_us;
        let frame = &mut probe.frame;
        frame.after_paint = Some(now);
        let (Some(slide), Some(begin)) = (probe.slide.as_mut(), frame.before_paint) else {
            return;
        };
        slide.first_frame.get_or_insert(now - slide.start);
        // The slide's first frame counts from the push, not from a frame
        // before it (the clock may have idled).
        let prev = frame
            .prev_before_paint
            .map_or(slide.start, |prev| prev.max(slide.start));
        let interval = begin.saturating_duration_since(prev);
        let interval_us = micros(interval);
        slide.intervals_us.push(interval_us);
        if is_slow(interval_us, refresh_us) {
            let ticks_layout = frame.layout.map(|layout| layout - begin);
            let paint = frame
                .paint
                .zip(frame.layout)
                .map(|(paint, layout)| paint - layout);
            tracing::info!(
                target: "frame_probe",
                "slow frame in {}: {:.1} ms (ticks+layout {:.1} ms, paint {:.1} ms, gap {:.1} ms)",
                slide.to,
                ms(interval),
                ms_or_zero(ticks_layout),
                ms_or_zero(paint),
                ms_or_zero(frame.gap),
            );
        }
    });
}

fn refresh_us(clock: &gdk::FrameClock) -> u64 {
    let timed = clock.current_timings().map(|t| t.refresh_interval());
    [timed, Some(clock.refresh_info(0).0)]
        .into_iter()
        .flatten()
        .find_map(|us| u64::try_from(us).ok().filter(|&us| us > 0))
        .unwrap_or(FALLBACK_REFRESH_US)
}

fn log_slide(slide: &Slide, end: End, refresh_us: u64) {
    let from = slide.from.as_deref().unwrap_or("?");
    let end = match end {
        End::Shown => "",
        End::Cancelled => " (cancelled)",
        End::Superseded => " (superseded)",
    };
    let total = ms(slide.start.elapsed());
    // Nothing painted: the first page's synchronous add, animations off
    // (Game Mode) or an unmapped view. Not worth an info line.
    let Some(first_frame) = slide.first_frame else {
        tracing::debug!(target: "frame_probe", "{from} → {}{end}: no frames, {total:.1} ms", slide.to);
        return;
    };
    let s = summarize(&slide.intervals_us, refresh_us);
    tracing::info!(
        target: "frame_probe",
        "{from} → {}{end}: {} frames, max {:.1} ms, p95 {:.1} ms, {} slow, first frame {:.1} ms, total {total:.1} ms",
        slide.to,
        s.frames,
        s.max_us as f64 / 1000.0,
        s.p95_us as f64 / 1000.0,
        s.slow,
        ms(first_frame),
    );
}

fn summarize(intervals_us: &[u64], refresh_us: u64) -> Summary {
    let mut sorted = intervals_us.to_vec();
    sorted.sort_unstable();
    // Nearest rank: the ceil(0.95 n)-th smallest.
    let p95_us = match sorted.len() {
        0 => 0,
        n => sorted[(n * 95).div_ceil(100) - 1],
    };
    Summary {
        frames: sorted.len(),
        max_us: sorted.last().copied().unwrap_or(0),
        p95_us,
        slow: sorted.iter().filter(|&&us| is_slow(us, refresh_us)).count(),
    }
}

/// Longer than 1.5 refresh intervals: at least one refresh was missed.
fn is_slow(interval_us: u64, refresh_us: u64) -> bool {
    interval_us * 2 > refresh_us * 3
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn ms_or_zero(d: Option<Duration>) -> f64 {
    d.map_or(0.0, ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_empty() {
        let want = Summary {
            frames: 0,
            max_us: 0,
            p95_us: 0,
            slow: 0,
        };
        assert_eq!(summarize(&[], 16_000), want);
    }

    #[test]
    fn summarize_one_interval() {
        let want = Summary {
            frames: 1,
            max_us: 40_000,
            p95_us: 40_000,
            slow: 1,
        };
        assert_eq!(summarize(&[40_000], 16_000), want);
    }

    #[test]
    fn p95_is_the_nearest_rank() {
        // 1..=20 ms, shuffled: ceil(0.95 * 20) = 19th smallest.
        let intervals: Vec<u64> = (1..=20).rev().map(|ms| ms * 1000).collect();
        let summary = summarize(&intervals, 100_000);
        assert_eq!(summary.p95_us, 19_000);
        assert_eq!(summary.max_us, 20_000);
        assert_eq!(summary.frames, 20);
    }

    #[test]
    fn slow_means_over_one_and_a_half_refreshes() {
        let summary = summarize(&[24_000, 24_001, 16_000], 16_000);
        assert_eq!(summary.slow, 1);
    }
}
