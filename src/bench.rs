//! `--screenshot` and `--bench`: tuiview-agent on its own, with no terminal and no
//! Screen Sharing connection, so neither touches the Mac's lock or anyone viewing it.

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::remote::agent::{self, AgentEvent, AgentStream, Scene};

/// Save a lossless picture of `host`'s whole screen to `path`, readable only by this
/// user: a screen can show anything.
pub fn screenshot(host: &str, path: &Path, pointer: bool) -> Result<String> {
    let png = agent::snapshot(host, pointer)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    // An existing file keeps its mode through `open`, so set it.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(&png)?;
    let size = png_size(&png)
        .map(|(w, h)| format!("{w}x{h}"))
        .unwrap_or_else(|| "a".into());
    Ok(format!(
        "saved {size} picture of {host} to {} ({} KB)",
        path.display(),
        png.len() / 1024
    ))
}

/// Width and height from a PNG's header.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.get(..8)? != b"\x89PNG\r\n\x1a\n" || png.get(12..16)? != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(png.get(16..20)?.try_into().ok()?);
    let h = u32::from_be_bytes(png.get(20..24)?.try_into().ok()?);
    Some((w, h))
}

/// What a bench run saw.
#[derive(Default)]
struct Run {
    size: Option<(u32, u32)>,
    locked: bool,
    frames: usize,
    keyframes: usize,
    bytes: usize,
    decode_us: Vec<u64>,
    encode_us: Vec<u64>,
    waited_us: Vec<u64>,
    /// Now minus the Mac's capture time, by the two clocks as they are.
    age_us: Vec<i64>,
    /// The best reading of the Mac's clock against ours: round trip, offset.
    clock: Option<(u64, i64)>,
    /// Share of the screen macOS said changed, per frame, in thousandths.
    changed: Vec<u64>,
    rects: HashMap<[u16; 4], usize>,
}

impl Run {
    fn add(&mut self, frame: &agent::Frame) {
        let cost = &frame.cost;
        self.frames += 1;
        self.keyframes += usize::from(cost.keyframe);
        self.bytes += cost.bytes;
        self.decode_us.push(crate::stats::micros(cost.decode));
        self.age_us
            .push(agent::now_us() as i64 - cost.captured_us as i64);
        if let Some(info) = &cost.info {
            self.encode_us.push(u64::from(info.encode_us));
            self.waited_us.push(u64::from(info.waited_us));
            let area: u64 = info
                .rects
                .iter()
                .map(|r| u64::from(r[2]) * u64::from(r[3]))
                .sum();
            let screen = u64::from(frame.width) * u64::from(frame.height);
            if let Some(share) = (area * 1000).checked_div(screen) {
                self.changed.push(share.min(1000));
            }
            for rect in &info.rects {
                *self.rects.entry(*rect).or_default() += 1;
            }
        }
    }

    fn report(&self, host: &str, elapsed: Duration, scene: Option<Scene>) -> String {
        let secs = elapsed.as_secs_f64().max(0.001);
        let mut out = String::new();
        let size = self
            .size
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| "?".into());
        let scene = match scene {
            Some(Scene::Stripes) => "stripes",
            Some(Scene::Square) => "square",
            None => "whatever was on screen",
        };
        out += &format!("tuiview-agent on {host}, {size}, {secs:.1} s, scene: {scene}\n");
        if self.locked {
            out += "  the screen was locked: this measured the lock screen\n";
        }
        out += &format!(
            "  frames        {} ({:.1}/s), {} keyframes\n",
            self.frames,
            self.frames as f64 / secs,
            self.keyframes
        );
        if self.frames == 0 {
            out += "  nothing changed on the screen, so nothing was sent\n";
            return out;
        }
        out += &format!(
            "  video         {:.2} Mbit/s, {:.1} KB a frame\n",
            self.bytes as f64 * 8.0 / secs / 1e6,
            self.bytes as f64 / self.frames as f64 / 1024.0
        );
        out += &format!(
            "  on the Mac    encode {}; screen to encoder {}\n",
            spread(&self.encode_us),
            spread(&self.waited_us)
        );
        out += &format!("  here          decode {}\n", spread(&self.decode_us));
        out += &match self.clock {
            Some((rtt, offset)) => {
                // Our clock minus theirs puts the capture time on our clock.
                let ages: Vec<u64> = self
                    .age_us
                    .iter()
                    .map(|age| (age + offset).max(0) as u64)
                    .collect();
                format!(
                    "  end to end    capture to decoded {} (the Mac's clock is {:+.1} ms from \
                     this one, to within {:.1} ms)\n",
                    spread(&ages),
                    offset as f64 / 1000.0,
                    rtt as f64 / 2000.0
                )
            }
            None => {
                let ages: Vec<u64> = self.age_us.iter().map(|age| (*age).max(0) as u64).collect();
                format!(
                    "  end to end    capture to decoded {} (clocks not compared)\n",
                    spread(&ages)
                )
            }
        };
        if !self.changed.is_empty() {
            let mut changed = self.changed.clone();
            changed.sort_unstable();
            out += &format!(
                "  changed       median {:.1}% of the screen a frame\n",
                changed[changed.len() / 2] as f64 / 10.0
            );
        }
        let mut rects: Vec<_> = self.rects.iter().collect();
        rects.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        if !rects.is_empty() {
            out += "  most often changed (x,y width x height):\n";
            for ([x, y, w, h], n) in rects.into_iter().take(6) {
                out += &format!("    {n:6}x  {x},{y} {w}x{h}\n");
            }
        }
        out
    }
}

/// "median 2.1 ms, p95 3.4 ms" for microsecond samples.
fn spread(samples: &[u64]) -> String {
    if samples.is_empty() {
        return "not reported".into();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0;
    format!("median {:.1} ms, p95 {:.1} ms", at(0.5), at(0.95))
}

/// Measure the agent's picture path for `seconds`, optionally over a test scene, and
/// optionally saving a screenshot halfway through.
pub fn run(
    host: &str,
    seconds: u32,
    scene: Option<Scene>,
    screenshot_to: Option<&Path>,
    pointer: bool,
) -> Result<String> {
    if let Some(scene) = scene {
        // Up before measuring starts, and down after it ends.
        agent::show_scene(host, scene, seconds + 3)?;
        std::thread::sleep(Duration::from_secs(1));
    }
    let shot = screenshot_to.map(|path| {
        let (host, path) = (host.to_string(), path.to_path_buf());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(f64::from(seconds) / 2.0));
            screenshot(&host, &path, pointer)
        })
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let stream = AgentStream::start(host, 60, 8_000_000, tx)?;
    let mut run = Run::default();
    let started = Instant::now();
    let length = Duration::from_secs(u64::from(seconds));
    runtime.block_on(async {
        // Ask the time throughout: a trip that meets no queue of video is the one to
        // believe, and one turns up sooner or later.
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        while let Some(left) = length.checked_sub(started.elapsed()) {
            tokio::select! {
                _ = ticker.tick() => stream.ping(),
                got = tokio::time::timeout(left, rx.recv()) => match got {
                    Ok(Some(AgentEvent::Format(w, h))) => run.size = Some((w, h)),
                    Ok(Some(AgentEvent::Frame(frame))) => run.add(&frame),
                    Ok(Some(AgentEvent::Locked(locked))) => run.locked |= locked,
                    Ok(Some(AgentEvent::Clock { offset_us, rtt_us })) => {
                        crate::stats::record(
                            "clock",
                            serde_json::json!({"offset_us": offset_us, "rtt_us": rtt_us}),
                        );
                        if run.clock.is_none_or(|(best, _)| rtt_us < best) {
                            run.clock = Some((rtt_us, offset_us));
                        }
                    }
                    Ok(Some(AgentEvent::Gone(why))) => anyhow::bail!("the agent stopped: {why}"),
                    Ok(None) | Err(_) => break,
                },
            }
        }
        Ok(())
    })?;
    let elapsed = started.elapsed();
    drop(stream);
    let mut report = run.report(host, elapsed, scene);
    if let Some(shot) = shot {
        match shot.join() {
            Ok(Ok(line)) => report += &format!("  {line}\n"),
            Ok(Err(err)) => report += &format!("  no screenshot: {err:#}\n"),
            Err(_) => report += "  no screenshot: the thread taking it failed\n",
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_png_header_gives_its_size() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&824u32.to_be_bytes());
        png.extend_from_slice(&1040u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((824, 1040)));
        assert_eq!(png_size(b"not a png at all, not at all"), None);
    }

    #[test]
    fn spread_gives_the_median_and_95th_percentile_in_ms() {
        let samples: Vec<u64> = (1..=100).map(|i| i * 1000).collect();
        assert_eq!(spread(&samples), "median 51.0 ms, p95 95.0 ms");
        assert_eq!(spread(&[]), "not reported");
    }
}
