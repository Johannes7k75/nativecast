//! Sound of several applications on Windows, which records only one process
//! tree at a time, or everything except one tree.
//!
//! The decisions are kept free of Windows calls so that they can be tested anywhere.

use crate::audio_select::{AudioSelection, is_chat};
use std::collections::{HashMap, VecDeque};

pub struct Process {
    pub parent: u32,
    pub name: String,
}

pub type Processes = HashMap<u32, Process>;

#[derive(Clone, PartialEq, Debug)]
pub enum Plan {
    /// One recording that leaves out a process tree.
    Except(u32),
    /// One recording for each of these process trees.
    Only(Vec<u32>),
}

fn ancestors(map: &Processes, pid: u32) -> impl Iterator<Item = u32> {
    // Process ids are reused, so parents may form a circle.
    std::iter::successors(map.get(&pid), |p| map.get(&p.parent)).map(|p| p.parent).take(32)
}

/// Walks up to the topmost process with the same executable name.
pub fn tree_root(map: &Processes, mut pid: u32) -> u32 {
    for _ in 0..16 {
        let Some(p) = map.get(&pid) else { break };
        match map.get(&p.parent) {
            Some(parent) if parent.name.eq_ignore_ascii_case(&p.name) && p.parent != pid => pid = p.parent,
            _ => break,
        }
    }
    pid
}

/// Decides what to record. `sessions` are the processes that own an audio session.
pub fn plan(selection: &AudioSelection, map: &Processes, sessions: &[u32], own: u32) -> Plan {
    let excluded = AudioSelection { enabled: true, include: selection.exclude.clone(), exclude: Vec::new() };
    let is_excluded = |p: &Process| !selection.exclude.is_empty() && excluded.wants(&p.name, is_chat(&p.name));

    if selection.include.is_empty() {
        let mut roots: Vec<_> =
            map.iter().filter(|(_, p)| is_excluded(p)).map(|(&pid, _)| tree_root(map, pid)).collect();
        roots.sort_unstable();
        roots.dedup();
        match roots[..] {
            [] => return Plan::Except(own),
            [pid] => return Plan::Except(pid),
            _ => {}
        }
    }

    // A recording also contains child processes, so it must not have excluded ones.
    let mut tainted: Vec<u32> = vec![own];
    tainted.extend(ancestors(map, own));
    for (&pid, _) in map.iter().filter(|(_, p)| is_excluded(p)) {
        tainted.extend(ancestors(map, pid));
    }
    let wanted = |pid: &u32| map.get(pid).is_some_and(|p| selection.wants(&p.name, is_chat(&p.name)));
    let mut pids: Vec<u32> = sessions.iter().copied().filter(|p| wanted(p) && !tainted.contains(p)).collect();
    pids.sort_unstable();
    pids.dedup();
    let all = pids.clone();
    pids.retain(|&pid| !ancestors(map, pid).any(|a| a != pid && all.contains(&a)));
    Plan::Only(pids)
}

/// How long to wait for the sound of all applications.
const LATENCY_US: u64 = 40_000;

/// Largest deviation of a timestamp that still counts as uninterrupted sound, 10 ms.
const JITTER: u64 = 480;

/// Adds up recordings by their timestamps, 48 kHz stereo.
pub struct Mixer {
    /// Position of `sum[0]` in frames since the clock started.
    start: u64,
    sum: VecDeque<[f32; 2]>,
    /// Where the next packet of each recording belongs.
    next: HashMap<u32, u64>,
}

fn to_frames(us: u64) -> u64 {
    us * 48 / 1000
}

impl Mixer {
    pub fn new(now_us: u64) -> Self {
        Self { start: to_frames(now_us.saturating_sub(LATENCY_US)), sum: VecDeque::new(), next: HashMap::new() }
    }

    pub fn add(&mut self, source: u32, pts_us: u64, interleaved: &[f32]) {
        let stamp = to_frames(pts_us);
        let at = self.next.get(&source).copied().filter(|n| n.abs_diff(stamp) <= JITTER).unwrap_or(stamp);
        let frames = interleaved.as_chunks::<2>().0;
        self.next.insert(source, at + frames.len() as u64);
        if at > self.start + 48_000 {
            return; // A second ahead can only be a broken timestamp.
        }
        let late = self.start.saturating_sub(at) as usize;
        let offset = at.saturating_sub(self.start) as usize;
        let frames = frames.get(late..).unwrap_or_default();
        if self.sum.len() < offset + frames.len() {
            self.sum.resize(offset + frames.len(), [0.0; 2]);
        }
        for (sum, frame) in self.sum.range_mut(offset..).zip(frames) {
            sum[0] += frame[0];
            sum[1] += frame[1];
        }
    }

    pub fn remove(&mut self, source: u32) {
        self.next.remove(&source);
    }

    /// Finished sound and its timestamp. Silence where nothing was recorded.
    pub fn take(&mut self, now_us: u64) -> Option<(Vec<f32>, u64)> {
        let end = to_frames(now_us.saturating_sub(LATENCY_US));
        let count = end.checked_sub(self.start).filter(|&n| n >= 480)?;
        if count > 48_000 {
            // The computer was asleep.
            *self = Self::new(now_us);
            return None;
        }
        self.sum.resize(self.sum.len().max(count as usize), [0.0; 2]);
        let samples = self.sum.drain(..count as usize).flatten().map(|s| s.clamp(-1.0, 1.0)).collect();
        let pts_us = self.start * 1000 / 48;
        self.start = end;
        Some((samples, pts_us))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: u32 = 99;

    fn processes() -> Processes {
        let list = [
            (1, 0, "explorer"),
            (10, 1, "Discord"),
            (11, 10, "Discord"),
            (20, 1, "firefox"),
            (21, 20, "firefox"),
            (30, 1, "ytm-rs"),
            (40, 1, "steam"),
            (41, 40, "game"),
            (OWN, 1, "nativecast"),
        ];
        list.into_iter().map(|(pid, parent, name)| (pid, Process { parent, name: name.into() })).collect()
    }

    fn check(include: &[&str], exclude: &[&str]) -> Plan {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        let s = AudioSelection { enabled: true, include: list(include), exclude: list(exclude) };
        plan(&s, &processes(), &[1, 11, 21, 30, 40, 41, OWN], OWN)
    }

    #[test]
    fn one_exclusion_needs_only_one_recording() {
        assert_eq!(check(&[], &["Discord"]), Plan::Except(10));
        assert_eq!(check(&[], &["not running"]), Plan::Except(OWN));
        assert_eq!(check(&[], &[]), Plan::Except(OWN));
    }

    #[test]
    fn several_apps_are_recorded_one_by_one() {
        assert_eq!(check(&["Firefox", "ytm-rs"], &["Discord"]), Plan::Only(vec![21, 30]));
        // Explorer started everything, so recording it would bring back Discord.
        assert_eq!(check(&[], &["Discord", "ytm-rs"]), Plan::Only(vec![21, 40]));
        assert_eq!(check(&["steam", "game"], &[]), Plan::Only(vec![40]));
        assert_eq!(check(&["steam", "firefox"], &["game"]), Plan::Only(vec![21]));
        assert_eq!(check(&["not running"], &[]), Plan::Only(vec![]));
    }

    #[test]
    fn circular_parents_do_not_hang() {
        let map: Processes =
            [(1, 2), (2, 1)].into_iter().map(|(pid, parent)| (pid, Process { parent, name: "a".into() })).collect();
        let s = AudioSelection { include: vec!["a".into()], ..AudioSelection::everything() };
        plan(&s, &map, &[1, 2], OWN);
        tree_root(&map, 1);
    }

    #[test]
    fn mixes_by_timestamp_and_fills_gaps_with_silence() {
        let mut m = Mixer::new(1_040_000);
        m.add(1, 1_000_000, &[0.25; 960]);
        m.add(1, 1_010_200, &[0.25; 960]); // jitter
        m.add(2, 1_010_000, &[0.5; 960]);
        m.add(2, 1_020_000, &[0.9; 960]);
        m.add(1, 1_020_000, &[0.9; 960]);
        let (out, pts) = m.take(1_080_000).unwrap();
        assert_eq!((out.len(), pts), (40 * 96, 1_000_000));
        let levels: Vec<f32> = out.chunks(960).map(|c| c[500]).collect();
        assert_eq!(levels, [0.25, 0.75, 1.0, 0.0]);
        assert_eq!([out[959], out[960]], [0.25, 0.75], "no gap between packets");
        // Too late for its place, but the rest is still used.
        m.add(3, 1_035_000, &[0.5; 960]);
        assert_eq!(m.take(1_090_000).unwrap().0[..482].iter().filter(|&&s| s == 0.5).count(), 480);
        assert!(m.take(1_090_100).is_none());
        // A restarted recording begins anew, not where the old one ended.
        m.remove(1);
        m.add(1, 1_050_000 + 9_000, &[0.5; 96]);
        assert_eq!(m.take(1_110_000).unwrap().0.iter().position(|&s| s > 0.0), Some(9 * 96));
    }
}
