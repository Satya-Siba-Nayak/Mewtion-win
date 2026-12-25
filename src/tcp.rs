use crate::config::{sanitize_ip, MewtionConfig};
use crate::sensor::MotionSample;
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::Duration;

pub fn parse_sample_line(line: &str) -> Option<MotionSample> {
    let parts: Vec<&str> = line.trim().split(',').collect();
    let sample = if parts.len() == 6 {
        let parse_f32 = |s: &str| -> Option<f32> {
            let cleaned = s.trim();
            cleaned
                .parse::<f32>()
                .ok()
                .or_else(|| cleaned.replace(',', ".").parse::<f32>().ok())
        };
        MotionSample {
            ax: parse_f32(parts[0])?,
            ay: parse_f32(parts[1])?,
            az: parse_f32(parts[2])?,
            gx: parse_f32(parts[3])?,
            gy: parse_f32(parts[4])?,
            gz: parse_f32(parts[5])?,
        }
    } else if parts.len() == 12 {
        // Mewtion-Android uses String.format("%.3f,...") without Locale.US, which formats
        // decimals with commas on European/non-US phone locales (12 comma-separated tokens).
        let parse_pair = |int_part: &str, frac_part: &str| -> Option<f32> {
            let combined = format!("{}.{}", int_part.trim(), frac_part.trim());
            combined.parse::<f32>().ok()
        };
        MotionSample {
            ax: parse_pair(parts[0], parts[1])?,
            ay: parse_pair(parts[2], parts[3])?,
            az: parse_pair(parts[4], parts[5])?,
            gx: parse_pair(parts[6], parts[7])?,
            gy: parse_pair(parts[8], parts[9])?,
            gz: parse_pair(parts[10], parts[11])?,
        }
    } else {
        return None;
    };

    if sample.ax.is_finite()
        && sample.ay.is_finite()
        && sample.az.is_finite()
        && sample.gx.is_finite()
        && sample.gy.is_finite()
        && sample.gz.is_finite()
    {
        Some(sample)
    } else {
        None
    }
}

fn write_status_if_changed(last_status: &mut String, status: &str) {
    if last_status != status {
        let _ = fs::write(MewtionConfig::status_path(), status);
        last_status.clear();
        last_status.push_str(status);
    }
}

fn current_ip(ip_ref: &Arc<Mutex<String>>) -> String {
    ip_ref
        .lock()
        .map(|g| sanitize_ip(&g))
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn current_source(source_ref: &Arc<Mutex<String>>) -> String {
    source_ref
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "Auto".to_string())
}

fn current_win_sensor_desc(win_sensor_desc: &Arc<Mutex<Option<String>>>) -> Option<String> {
    win_sensor_desc.lock().ok().and_then(|g| g.clone())
}

fn sleep_responsive(
    ip_ref: &Arc<Mutex<String>>,
    source_ref: &Arc<Mutex<String>>,
    expected_ip: &str,
    expected_source: &str,
) {
    for _ in 0..4 {
        sleep(Duration::from_millis(200));
        if current_ip(ip_ref) != expected_ip || current_source(source_ref) != expected_source {
            break;
        }
    }
}

pub fn run_tcp_bridge_blocking<F>(
    ip_ref: Arc<Mutex<String>>,
    source_ref: Arc<Mutex<String>>,
    win_sensor_desc: Arc<Mutex<Option<String>>>,
    mut on_sample: F,
) where
    F: FnMut(MotionSample),
{
    let mut last_status = String::new();

    loop {
        let source_pref = current_source(&source_ref);

        // When user explicitly selected built-in PC sensors, stay idle on TCP and report PC sensor state.
        if source_pref.eq_ignore_ascii_case("BuiltIn") {
            let status = match current_win_sensor_desc(&win_sensor_desc) {
                Some(desc) => format!("Active: Built-in ({desc})"),
                None => "No built-in PC accelerometer detected".to_string(),
            };
            write_status_if_changed(&mut last_status, &status);
            sleep(Duration::from_millis(400));
            continue;
        }

        let target_ip = current_ip(&ip_ref);
        let target_address = format!("{target_ip}:8765");

        let connect_result = target_address
            .to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.next())
            .map(|addr: SocketAddr| TcpStream::connect_timeout(&addr, Duration::from_millis(1200)))
            .unwrap_or_else(|| TcpStream::connect(&target_address));

        match connect_result {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
                let _ = stream.set_nodelay(true);

                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let mut received_valid_sample = false;

                while let Ok(bytes_read) = reader.read_line(&mut line) {
                    if bytes_read == 0 {
                        break; // Connection closed (e.g., adb forward with phone app closed)
                    }
                    if let Some(sample) = parse_sample_line(&line) {
                        if !received_valid_sample {
                            received_valid_sample = true;
                            write_status_if_changed(
                                &mut last_status,
                                &format!("Connected to Phone ({target_address})"),
                            );
                        }
                        on_sample(sample);
                    }
                    line.clear();

                    // Reconnect immediately if user changed target IP or switched to BuiltIn mode
                    if current_ip(&ip_ref) != target_ip
                        || current_source(&source_ref).eq_ignore_ascii_case("BuiltIn")
                    {
                        break;
                    }
                }

                let waiting_status = if source_pref.eq_ignore_ascii_case("Auto") {
                    match current_win_sensor_desc(&win_sensor_desc) {
                        Some(desc) => {
                            format!("Active: Built-in ({desc}) · Waiting for Phone at {target_address}")
                        }
                        None => {
                            if received_valid_sample {
                                format!("Disconnected — waiting for {target_address}...")
                            } else {
                                format!("Waiting for Phone at {target_address}...")
                            }
                        }
                    }
                } else if received_valid_sample {
                    format!("Disconnected — waiting for {target_address}...")
                } else {
                    format!("Waiting for Phone at {target_address}...")
                };
                write_status_if_changed(&mut last_status, &waiting_status);

                // Always back off after EOF/disconnect to prevent 100% CPU hot-loops when
                // `adb forward` accepts and immediately closes while Mewtion-Android is closed.
                sleep_responsive(&ip_ref, &source_ref, &target_ip, &source_pref);
            }
            Err(_) => {
                let waiting_status = if source_pref.eq_ignore_ascii_case("Auto") {
                    match current_win_sensor_desc(&win_sensor_desc) {
                        Some(desc) => {
                            format!("Active: Built-in ({desc}) · Waiting for Phone at {target_address}")
                        }
                        None => format!("Waiting for Phone at {target_address}..."),
                    }
                } else {
                    format!("Waiting for Phone at {target_address}...")
                };
                write_status_if_changed(&mut last_status, &waiting_status);
                sleep_responsive(&ip_ref, &source_ref, &target_ip, &source_pref);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_sample_line() {
        let sample = parse_sample_line("1.25,-0.5,0.0,0.01,-0.02,0.35\n").unwrap();
        assert!((sample.ax - 1.25).abs() < 1e-5);
        assert!((sample.ay - (-0.5)).abs() < 1e-5);
        assert!((sample.gz - 0.35).abs() < 1e-5);

        let euro = parse_sample_line("1,250,-0,500,0,000,0,010,-0,020,0,350\n").unwrap();
        assert!((euro.ax - 1.25).abs() < 1e-5);
        assert!((euro.ay - (-0.5)).abs() < 1e-5);
        assert!((euro.gz - 0.35).abs() < 1e-5);

        assert!(parse_sample_line("invalid,line").is_none());
        assert!(parse_sample_line("1,2,3,4,5,not_a_float").is_none());
        assert!(parse_sample_line("NaN,0,0,0,0,0").is_none());
    }
}
