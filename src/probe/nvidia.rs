// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! NVIDIA memory from `nvidia-smi --query-gpu`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::{procs, run_tool, ProbeError, VramProbe, VramReading, TOOL_TIMEOUT};

pub const DEFAULT_TTL: Duration = Duration::from_millis(200);

/// One call returns used and total. A successful result is cached briefly so a burst of
/// readers spawns the tool once; failures are never cached.
#[derive(Debug)]
pub struct NvidiaSmiProbe {
    binary: String,
    index: u32,
    ttl: Duration,
    cache: Mutex<Option<(Instant, VramReading)>>,
}

impl NvidiaSmiProbe {
    pub fn new(binary: impl Into<String>, index: u32) -> Self {
        Self {
            binary: binary.into(),
            index,
            ttl: DEFAULT_TTL,
            cache: Mutex::new(None),
        }
    }

    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }
}

fn parse(out: &str) -> Option<(u64, u64)> {
    let mut it = out.trim().split(',');
    let used = it.next()?.trim().parse().ok()?;
    let total = it.next()?.trim().parse().ok()?;
    it.next().is_none().then_some((used, total))
}

/// `pid, used MiB` per line. None when a line has no number (`[N/A]`): the list is incomplete.
fn parse_apps(out: &str) -> Option<BTreeMap<u32, u64>> {
    let mut apps = BTreeMap::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let (pid, used) = line.split_once(',')?;
        *apps.entry(pid.trim().parse().ok()?).or_default() += used.trim().parse::<u64>().ok()?;
    }
    Some(apps)
}

#[async_trait]
impl VramProbe for NvidiaSmiProbe {
    fn device(&self) -> String {
        format!("nvidia:{}", self.index)
    }

    async fn read(&self) -> Result<VramReading, ProbeError> {
        // Held across the spawn so concurrent readers share one invocation.
        let mut cache = self.cache.lock().await;
        if let Some((at, r)) = *cache {
            if at.elapsed() < self.ttl {
                return Ok(r);
            }
        }
        let argv = [
            self.binary.clone(),
            "--query-gpu=memory.used,memory.total".into(),
            "--format=csv,noheader,nounits".into(),
            "-i".into(),
            self.index.to_string(),
        ];
        let out = run_tool(&argv, TOOL_TIMEOUT).await?;
        let (used, total) = parse(&out).ok_or_else(|| {
            ProbeError::Parse(format!(
                "{}: unexpected output {:?}",
                self.binary,
                out.trim()
            ))
        })?;
        let r = VramReading {
            used_mib: used,
            total_mib: total,
            gtt_used_mib: None,
        };
        *cache = Some((Instant::now(), r));
        Ok(r)
    }

    /// The compute (CUDA) processes; nvidia-smi does not list programs that only draw here.
    async fn processes(&self) -> Option<Vec<procs::ProcUse>> {
        let argv = [
            self.binary.clone(),
            "--query-compute-apps=pid,used_memory".into(),
            "--format=csv,noheader,nounits".into(),
            "-i".into(),
            self.index.to_string(),
        ];
        let apps = parse_apps(&run_tool(&argv, TOOL_TIMEOUT).await.ok()?)?;
        Some(
            apps.into_iter()
                .filter_map(|(pid, mib)| procs::describe(Path::new("/proc"), pid, mib))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_use_of_each_process() {
        let apps = parse_apps("1234, 500\n99, 20\n1234, 6\n").unwrap();
        assert_eq!(apps, BTreeMap::from([(99, 20), (1234, 506)]));
        assert_eq!(parse_apps("\n"), Some(BTreeMap::new()));
        assert_eq!(parse_apps("1234, 500\n99, [N/A]\n"), None);
    }
}
