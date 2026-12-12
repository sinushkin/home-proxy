//! Прогон трафика через `vps` и `vps::relay` без TUN, маршрутов и прав: три роли одной программы.
//! Сервер возвращает клиенту всё, что получил.
//!
//! ```text
//!   relay_bench server <my-ip> <порт> <порты слотов a-b> <GUID сервера> <GUID клиента>
//!                      <GUID релея> <ip релея> <порты знакомства релея для сервера a-b>
//!   relay_bench relay  <my-ip> <порт для клиентов> <порты клиентов a-b> <порты знакомства a-b>
//!                      <порты каналов a-b> <ip:порт сервера> <GUID релея> <GUID сервера>
//!   relay_bench client <ip:порт сервера или релея> <GUID клиента> <GUID сервера> <секунд> <пакетов/с>
//! ```

use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use connection::discovery::Discovery;
use connection::multilink::{MultiLink, MultiLinkOptions};
use connection::vps::{relay, Bootstrap};
use uuid::Uuid;

/// Размер пакета клиента: как полный IP-пакет туннеля.
const SIZE: usize = 1400;
const REPORT: Duration = Duration::from_secs(10);

fn range(value: &str) -> Result<RangeInclusive<u16>> {
    let (a, b) = value.split_once('-').context("диапазон портов «a-b»")?;
    Ok(a.parse()?..=b.parse()?)
}

#[tokio::main]
async fn main() -> Result<()> {
    hp_logging::init().ok();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["server", ip, port, slots, server_id, client_id, relay_id, relay_ip, knock] => {
            let ip: IpAddr = ip.parse()?;
            let (server_id, client_id, relay_id): (Uuid, Uuid, Uuid) = (server_id.parse()?, client_id.parse()?, relay_id.parse()?);
            let bootstrap = Bootstrap::bind(port.parse()?, range(slots)?).await?;
            let target = Some((relay_ip.parse()?, range(knock)?));
            let relay_side = relay::connect(&bootstrap, ip, server_id, relay_id, target, relay::link_options()).await?;
            let discovery = Discovery::VpsServer { public_ip: ip, bootstrap: bootstrap.clone() };
            let (link, mut incoming) =
                MultiLink::start_discovery("клиент", discovery, server_id, client_id, MultiLinkOptions::default()).await?;
            let mut report = tokio::time::interval(REPORT);
            let mut echoed = 0u32;
            loop {
                tokio::select! {
                    Some(packet) = incoming.recv() => {
                        if link.send_data(&packet.payload).await.is_ok() {
                            echoed = echoed.wrapping_add(1);
                        }
                    }
                    _ = report.tick() => {
                        let channels: Vec<usize> = relay_side.links.iter().map(|l| l.status().in_work()).collect();
                        log::info!("ИТОГ сервер: каналы с релеем [начаты релеем, начаты нами] {channels:?}, клиент {}, возвращено {echoed}", link.status().in_work());
                    }
                }
            }
        }
        ["relay", ip, port, sessions, knock, slots, server, relay_id, server_id] => {
            let relay = relay::start(relay::RelayConfig {
                server: server.parse::<SocketAddr>()?,
                my_id: relay_id.parse()?,
                server_id: server_id.parse()?,
                public_ip: Some(ip.parse()?),
                bootstrap_port: port.parse()?,
                ports: range(sessions)?,
                options: relay::link_options(),
                listen: Some(relay::ListenConfig { knock_ports: range(knock)?, slot_ports: range(slots)? }),
            })
            .await?;
            let mut report = tokio::time::interval(REPORT);
            loop {
                report.tick().await;
                let channels: Vec<usize> = relay.links.iter().map(|l| l.status().in_work()).collect();
                log::info!("ИТОГ релей: каналы с сервером [начаты нами, начаты сервером] {channels:?}");
            }
        }
        ["client", server, client_id, server_id, seconds, rate] => {
            let discovery = Discovery::VpsClient { server: server.parse()? };
            let (link, mut incoming) =
                MultiLink::start_discovery("клиент", discovery, client_id.parse()?, server_id.parse()?, MultiLinkOptions::default()).await?;
            let waiting = Instant::now();
            while link.status().in_work() < 4 {
                if waiting.elapsed() > Duration::from_secs(60) {
                    println!("ИТОГ клиент {server}: за 60 с открыто каналов {} из 4", link.status().in_work());
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            println!("клиент {server}: 4 канала за {:.1} с", waiting.elapsed().as_secs_f32());
            let (seconds, rate): (u64, u32) = (seconds.parse()?, rate.parse()?);
            let start = Instant::now();
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            let (mut sent, mut got, mut window) = (0u32, 0u32, (0u32, 0u32, start));
            let mut rtt_ms: Vec<u32> = Vec::new();
            let mut packet = [0u8; SIZE];
            let end = tokio::time::sleep(Duration::from_secs(seconds + 2));
            tokio::pin!(end);
            loop {
                tokio::select! {
                    _ = tick.tick(), if start.elapsed().as_secs() < seconds => {
                        // Сколько пакетов должно было уйти к этому моменту при заданной частоте.
                        let due = (start.elapsed().as_millis() as u32).saturating_mul(rate) / 1000;
                        while sent < due {
                            packet[..4].copy_from_slice(&(start.elapsed().as_millis() as u32).to_be_bytes());
                            if link.send_data(&packet).await.is_ok() { window.0 += 1; }
                            sent += 1;
                        }
                    }
                    Some(back) = incoming.recv() => {
                        if let Some(at) = back.payload.get(..4) {
                            let at = u32::from_be_bytes(at.try_into()?);
                            rtt_ms.push((start.elapsed().as_millis() as u32).saturating_sub(at));
                            got += 1;
                            window.1 += 1;
                        }
                        if window.2.elapsed() >= REPORT {
                            println!("  {:>3} с: ушло {}, вернулось {}, каналов {}", start.elapsed().as_secs(), window.0, window.1, link.status().in_work());
                            window = (0, 0, Instant::now());
                        }
                    }
                    _ = &mut end => break,
                }
            }
            rtt_ms.sort_unstable();
            let at = |q: usize| rtt_ms.get(rtt_ms.len().saturating_sub(1) * q / 100).copied().unwrap_or(0);
            let status = link.status();
            let mut paths: Vec<String> = status.holes.iter().map(|h| h.via.as_deref().map_or("напрямую".into(), |v| format!("через {v}"))).collect();
            paths.sort();
            paths.dedup();
            println!(
                "ИТОГ клиент {server}: отправлено {sent}, вернулось {got}, потеряно {:.2}%, {:.1} Мбит/с в каждую сторону, RTT мс p50 {} p95 {} p99 {}, пути: {}",
                100.0 * f64::from(sent.saturating_sub(got)) / f64::from(sent.max(1)),
                f64::from(got) * SIZE as f64 * 8.0 / seconds as f64 / 1e6,
                at(50), at(95), at(99), paths.join(", ")
            );
            Ok(())
        }
        _ => bail!("неверные аргументы, см. описание в начале файла"),
    }
}
