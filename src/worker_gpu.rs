use super::{Command, Duration, WorkerMetrics, capture};

/// A scheduling backend (CUDA, Metal, etc.) is independent of access to device statistics.
pub(super) async fn measure(mut metrics: WorkerMetrics) -> WorkerMetrics {
    let mut probe;
    #[cfg(target_os = "macos")]
    {
        probe = Command::new("/usr/sbin/ioreg");
        probe.args(["-r", "-c", "IOAccelerator", "-d", "1", "-w", "0"]);
    }
    #[cfg(not(target_os = "macos"))]
    {
        probe = Command::new("nvidia-smi");
        probe.args([
            "--query-gpu=utilization.gpu",
            "--format=csv,noheader,nounits",
        ]);
    }
    if let Ok(Ok(text)) = tokio::time::timeout(Duration::from_secs(2), capture(probe)).await {
        #[cfg(target_os = "macos")]
        let readings = accelerator_readings(&text);
        #[cfg(not(target_os = "macos"))]
        let readings = text.lines();
        metrics.gpu_percent = readings.filter_map(percent).reduce(f64::max);
    }
    #[cfg(target_os = "linux")]
    {
        // A driver can stall while reading sysfs. The blocking task keeps the permit
        // even if we time out, so later heartbeats cannot pile up more blocked reads.
        static DRM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        if let Ok(permit) = DRM.try_acquire() {
            let probe = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                std::fs::read_dir("/sys/class/drm")
                    .ok()?
                    .flatten()
                    .filter_map(|card| {
                        card.file_name()
                            .to_str()?
                            .strip_prefix("card")?
                            .parse::<u32>()
                            .ok()?;
                        percent(
                            &std::fs::read_to_string(card.path().join("device/gpu_busy_percent"))
                                .ok()?,
                        )
                    })
                    .reduce(f64::max)
            });
            if let Ok(Ok(Some(busy))) = tokio::time::timeout(Duration::from_secs(2), probe).await {
                metrics.gpu_percent = Some(metrics.gpu_percent.unwrap_or_default().max(busy));
            }
        }
    }
    metrics
}

fn percent(value: &str) -> Option<f64> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| (0.0..=100.0).contains(v))
}

#[cfg(any(target_os = "macos", test))]
fn accelerator_readings(text: &str) -> impl Iterator<Item = &str> {
    text.split("\"Device Utilization %\"")
        .skip(1)
        .filter_map(|field| {
            field
                .trim_start()
                .strip_prefix('=')?
                .split([',', '}', '\n'])
                .next()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utilization_distinguishes_idle_from_unavailable_and_uses_busiest_adapter() {
        let nvidia = "0\r\n[N/A]\r\n 42 \r\n9\r\n";
        assert_eq!(
            nvidia.lines().filter_map(percent).reduce(f64::max),
            Some(42.0)
        );
        assert_eq!(percent("0\n"), Some(0.0));
        for invalid in ["N/A", "", "-1", "101", "NaN", "inf"] {
            assert_eq!(percent(invalid), None);
        }
        let apple = r#""PerformanceStatistics" = {"Renderer Utilization %"=99,"Device Utilization %"=0,"x"=17}
                       "PerformanceStatistics" = {"Device Utilization %" = 12}"#;
        assert_eq!(
            accelerator_readings(apple)
                .filter_map(percent)
                .collect::<Vec<_>>(),
            [0.0, 12.0]
        );
    }
}
