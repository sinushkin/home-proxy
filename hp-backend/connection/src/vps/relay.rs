//! Релеи VPS-сервера (`vps-relay`): для клиента релей — ещё один такой же сервер (знакомство на
//! его порт, дыра на выданный им порт), а сам релей лишь перекладывает пакеты на настоящий сервер.
//!
//! Релей приходит к серверу сам — как VPS-клиент по своему GUID (`relays.txt` сервера), с белого
//! или серого адреса. Если у релея белый IP и заданы порты знакомства, сервер одновременно так же
//! приходит к релею: обе стороны ходят друг к другу одинаково, и где фильтр режет одно из
//! направлений, работает набор каналов другого. По живым каналам любого из двух наборов идут
//! служебные сообщения (`Control::Relay*`):
//!
//! ```text
//!   релей → сервер   RelayHello { ip, порт знакомства }        раз в 30 с; пустой ip — адрес, с которого пришёл
//!   клиент → релей   запрос знакомства (как серверу)
//!   релей → сервер   RelayKnock { пакет, откуда }              ключей клиентов релей не знает
//!   сервер → релей   RelayOpen { token }                       сервер завёл дыру (порт P)
//!   релей → сервер   RelayReady { token, порт релея Q }        канал клиента `token` на порту Q
//!   сервер → релей   RelayReply { ответ, кому }                «твоя дыра — релей:Q», с порта знакомства релея
//!   клиент ↔ релей:Q ═ кадры по каналам релея ═ сервер → 127.0.0.1:P
//! ```
//!
//! Пакеты клиента едут между релеем и сервером кадрами `номер канала (2 байта) ‖ датаграмма` по уже открытым каналам
//! набора (`LINK_MIN..=LINK_MAX`), поэтому новый канал клиента не требует нового потока между
//! релеем и сервером. На сервере кадр попадает в дыру через сокет на 127.0.0.1.
//!
//! Раз в минуту сервер шлёт каждому клиенту `RelayOffer`: порты знакомства подключённых релеев и
//! долю новых дыр через них (`announce`).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::{lease_and_bind, Bootstrap, NAME_LEN};
use crate::auth::peer_name;
use crate::discovery::Discovery;
use crate::multilink::{AbortOnDrop, Control, LinkRegistry, LinkStatus, MultiLink, MultiLinkOptions, Relayed};
use crate::pool::Packet;
use crate::holes::PoolPolicy;
use crate::port_pool::{PortLease, PortPool};
use crate::proto::{RelayHello, RelayKnock, RelayOffer, RelayOpen, RelayReady, RelayReply};

/// Доля новых дыр клиентов через релеи по умолчанию, %.
pub const DEFAULT_SHARE: u8 = 50;

/// Как часто сервер напоминает клиенту разрешённые релеи и сколько разрешение действует у клиента
/// (три напоминания: одно-два потерянных сообщения его не отменяют).
const ANNOUNCE: Duration = Duration::from_secs(60);
const VALID: Duration = Duration::from_secs(180);
/// Как часто сервер проверяет, пора ли объявить релеи клиенту (первый раз — как только есть что).
const ANNOUNCE_CHECK: Duration = Duration::from_secs(5);
/// По скольким живым дырам шлём объявление (на случай потери пакета).
const ANNOUNCE_COPIES: usize = 3;
/// Сколько сервер ждёт, пока релей заведёт сессию.
const OPEN_WAIT: Duration = Duration::from_secs(5);
/// Keep-alive релея к серверу: `RelayHello` по случайной дыре раз в столько, если за это время
/// релей и так ничего серверу не отправил (заодно напоминает порт знакомства).
const KEEPALIVE: Duration = Duration::from_secs(5);
/// `RelayHello` (порт знакомства) уходит не реже этого, даже если обмен и так идёт.
const HELLO_EVERY: Duration = Duration::from_secs(30);
/// Сервер: от релея нет пакетов дольше этого — релей выбывает, клиентам сразу новый список.
const SILENCE: Duration = Duration::from_secs(10);
/// Как часто сервер проверяет, жив ли релей.
const LIVENESS_CHECK: Duration = Duration::from_secs(1);
/// Сессия релея без пакетов в обе стороны дольше этого закрывается (keep-alive дыр — 2–10 с).
const SESSION_IDLE: Duration = Duration::from_secs(120);
/// Буфер под пакет: пакет в дыре не больше 1500 байт.
const BUF: usize = 2048;
/// Очередь служебных сообщений релея от обоих наборов каналов.
const CONTROL_QUEUE: usize = 64;
/// Очередь пакетов одного канала клиента.
const SESSION_QUEUE: usize = 256;

// ---------------------------------------------------------------------------------------------
// Сервер
// ---------------------------------------------------------------------------------------------

/// Релей в статусе сервера.
#[derive(Clone, Debug)]
pub struct RelayInfo {
    /// Имя — первая группа GUID релея.
    pub name: String,
    /// Порт знакомства релея для клиентов (из `RelayHello`); `None` — ещё не сообщил.
    pub public: Option<SocketAddr>,
    /// На связи (пакеты от релея за последние `SILENCE`): только такие уходят клиентам.
    pub alive: bool,
    /// Каналы с релеем (лучший из наборов); `None` — связь с релеем не заведена.
    pub link: Option<LinkStatus>,
}

/// Релеи процесса сервера (общие для всех клиентов, живут в `Bootstrap`).
pub(crate) struct Relays {
    inner: Mutex<Inner>,
    /// Поколение списка релеев: растёт, когда релей появился, выбыл или сменил адрес — задачи
    /// объявления клиентам шлют новый список сразу.
    changes: watch::Sender<u64>,
}

impl Default for Relays {
    fn default() -> Self {
        Self { inner: Mutex::default(), changes: watch::channel(0).0 }
    }
}

#[derive(Default)]
struct Inner {
    /// Доля новых дыр через релеи, % (`None` — по умолчанию).
    share: Option<u8>,
    relays: HashMap<String, Entry>,
    next_token: u16,
    /// Поручения сессий, ждущие `RelayReady`: token → порт релея.
    pending: HashMap<u16, oneshot::Sender<u16>>,
    /// Каналы клиентов: token → очередь пакетов в дыру сервера.
    sessions: HashMap<u16, mpsc::Sender<Packet>>,
}

#[derive(Default)]
struct Entry {
    /// Наборы каналов с релеем: которые начал он и (если сервер ходит к нему) которые начали мы.
    links: Vec<Channels>,
    /// Порт знакомства релея для клиентов (из `RelayHello`).
    public: Option<SocketAddr>,
}

impl Entry {
    /// На связи: в списке для клиентов только такие.
    fn alive(&self) -> bool {
        self.links.iter().any(|c| c.alive)
    }

    /// Набор, по которому говорить с релеем: из тех, где есть пакеты, — с большим числом каналов.
    fn best(&self) -> Option<Arc<MultiLink>> {
        self.links.iter().filter_map(|c| Some((c.alive, c.link.upgrade()?))).max_by_key(|(alive, l)| (*alive, l.live_count())).map(|(_, l)| l)
    }
}

/// Один набор каналов с релеем.
struct Channels {
    /// `Weak` — реестр не держит `MultiLink` живым.
    link: Weak<MultiLink>,
    /// По набору недавно были пакеты (`SILENCE`).
    alive: bool,
}

impl Relays {
    pub(crate) fn set_share(&self, share: u8) {
        self.inner.lock().unwrap().share = Some(share.min(100));
    }

    pub(crate) fn status(&self) -> Vec<RelayInfo> {
        let inner = self.inner.lock().unwrap();
        let mut relays: Vec<RelayInfo> = inner
            .relays
            .iter()
            .map(|(name, e)| RelayInfo { name: name.clone(), public: e.public, alive: e.alive(), link: e.best().map(|l| l.status()) })
            .collect();
        relays.sort_by(|a, b| a.name.cmp(&b.name));
        relays
    }

    pub(crate) fn is_relay(&self, name: &str) -> bool {
        self.inner.lock().unwrap().relays.contains_key(name)
    }

    fn expect(&self, name: &str) {
        self.inner.lock().unwrap().relays.insert(name.to_string(), Entry::default());
    }

    /// Добавляет набор каналов релея; возвращает его номер для `set_alive`.
    fn attach(&self, name: &str, link: Weak<MultiLink>) -> usize {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.relays.entry(name.to_string()).or_default();
        entry.links.push(Channels { link, alive: false });
        entry.links.len() - 1
    }

    fn set_public(&self, name: &str, public: SocketAddr) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.relays.get_mut(name)
            && entry.public != Some(public)
        {
            log::info!("релей {name}: порт знакомства для клиентов {public}");
            entry.public = Some(public);
            drop(inner);
            self.changes.send_modify(|g| *g = g.wrapping_add(1));
        }
    }

    fn set_alive(&self, name: &str, set: usize, alive: bool) {
        let mut inner = self.inner.lock().unwrap();
        let Some(entry) = inner.relays.get_mut(name) else { return };
        let before = entry.alive();
        let Some(channels) = entry.links.get_mut(set) else { return };
        channels.alive = alive;
        let after = entry.alive();
        if before != after {
            if after {
                log::info!("релей {name}: на связи");
            } else {
                log::warn!("релей {name}: нет пакетов дольше {SILENCE:?} — убираем из списка клиентов");
            }
            drop(inner);
            self.changes.send_modify(|g| *g = g.wrapping_add(1));
        }
    }

    fn link(&self, name: &str) -> Option<Arc<MultiLink>> {
        self.inner.lock().unwrap().relays.get(name)?.best()
    }

    /// Ответ клиенту на знакомство, пришедшее через релей `name`.
    pub(crate) async fn reply(&self, name: &str, to: SocketAddr, packet: Vec<u8>) {
        if let Some(link) = self.link(name) {
            let _ = link.send_control(Control::RelayReply(RelayReply { packet, to: to.to_string() })).await;
        }
    }

    /// Поручить релею `name` канал клиента для дыры сервера на порту `server_port`: адрес для клиента.
    /// Пакеты между релеем и этой дырой дальше носит задача `pump`.
    pub(crate) async fn open(self: &Arc<Self>, name: &str, server_port: u16) -> Option<SocketAddr> {
        // Дыра сервера видит клиента как локальный сокет.
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.ok()?;
        socket.connect(("127.0.0.1", server_port)).await.ok()?;
        let (to_hole, from_relay) = mpsc::channel(SESSION_QUEUE);
        let (link, public, token, rx) = {
            let mut inner = self.inner.lock().unwrap();
            let entry = inner.relays.get(name)?;
            let (link, public) = (entry.best()?, entry.public?);
            // Ожидания, брошенные на полпути (задачу дыры прервали), больше никто не ждёт.
            inner.pending.retain(|_, tx| !tx.is_closed());
            // Начало случайное: после перезапуска номера не совпадают с каналами прошлого запуска.
            if inner.next_token == 0 {
                inner.next_token = u16::from_le_bytes(Uuid::new_v4().into_bytes()[..2].try_into().expect("2 байта"));
            }
            // Занятые номера пропускаем: после круга номер не должен достаться второму каналу.
            let token = (0..=u16::MAX).find_map(|_| {
                inner.next_token = inner.next_token.wrapping_add(1);
                (!inner.sessions.contains_key(&inner.next_token) && !inner.pending.contains_key(&inner.next_token)).then_some(inner.next_token)
            })?;
            let (tx, rx) = oneshot::channel();
            inner.pending.insert(token, tx);
            (link, public, token, rx)
        };
        let sent = link.send_control(Control::RelayOpen(RelayOpen { token: u32::from(token) })).await;
        let port = match sent {
            Ok(_) => tokio::time::timeout(OPEN_WAIT, rx).await.ok().and_then(Result::ok),
            Err(_) => None,
        };
        self.inner.lock().unwrap().pending.remove(&token);
        let port = port?;
        // Канал заносим только теперь, вместе с задачей, которая его по таймауту уберёт: пакеты
        // клиента раньше ответа всё равно не придут.
        self.inner.lock().unwrap().sessions.insert(token, to_hole);
        tokio::spawn(pump(self.clone(), name.to_string(), token, socket, from_relay));
        Some(SocketAddr::new(public.ip(), port))
    }

    fn ready(&self, token: u16, port: u16) {
        if let Some(tx) = self.inner.lock().unwrap().pending.remove(&token) {
            let _ = tx.send(port);
        }
    }

    /// Пакет клиента, пришедший от релея: в дыру своего канала.
    fn data(&self, data: Relayed) {
        if let Some(to_hole) = self.inner.lock().unwrap().sessions.get(&data.token) {
            let _ = to_hole.try_send(data.packet);
        }
    }

    /// Разрешение для клиентов: живые релеи с известным портом знакомства (пустой список — релеев нет).
    fn offer(&self) -> RelayOffer {
        let inner = self.inner.lock().unwrap();
        let share = inner.share.unwrap_or(DEFAULT_SHARE);
        let mut relays: Vec<String> = if share == 0 {
            Vec::new()
        } else {
            inner.relays.values().filter(|e| e.alive()).filter_map(|e| e.public.map(|a| a.to_string())).collect()
        };
        relays.sort();
        RelayOffer { relays, share: u32::from(share), valid_secs: VALID.as_secs() as u32 }
    }
}

/// Канал клиента на сервере: пакеты релея — в дыру, ответы дыры — релею. Живёт, пока есть пакеты.
async fn pump(relays: Arc<Relays>, name: String, token: u16, socket: UdpSocket, mut from_relay: mpsc::Receiver<Packet>) {
    let mut buf = [0u8; BUF];
    let idle = tokio::time::sleep(SESSION_IDLE);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            Some(packet) = from_relay.recv() => {
                let _ = socket.send(&packet).await;
            }
            // Ошибка здесь — дыра закрыта (ICMP port unreachable): ждём простоя.
            Ok(n) = socket.recv(&mut buf) => {
                let Some(link) = relays.link(&name) else { continue };
                let _ = link.send_relayed(token, &buf[..n]).await;
            }
            _ = &mut idle => break,
        }
        idle.as_mut().reset(tokio::time::Instant::now() + SESSION_IDLE);
    }
    relays.inner.lock().unwrap().sessions.remove(&token);
}

/// Сообщает клиенту разрешённые релеи: как только они есть и у клиента есть живые дыры, затем раз в
/// минуту; список изменился (релей выбыл, появился) — сразу. Опустел — клиенту пустой список (он
/// перестаёт открывать дыры через релеи); релеев не было вовсе — молчим.
pub(crate) async fn announce(relays: Arc<Relays>, registry: Arc<Mutex<LinkRegistry>>) {
    let mut changes = relays.changes.subscribe();
    let mut last: Option<(Instant, Vec<String>)> = None;
    let mut ticker = tokio::time::interval(ANNOUNCE_CHECK);
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            Ok(()) = changes.changed() => {}
        }
        let offer = relays.offer();
        let due = match &last {
            None => !offer.relays.is_empty(),
            Some((at, sent)) => *sent != offer.relays || (!offer.relays.is_empty() && at.elapsed() >= ANNOUNCE),
        };
        if !due {
            continue;
        }
        let links = registry.lock().unwrap().links();
        if links.is_empty() {
            continue;
        }
        for link in links.iter().take(ANNOUNCE_COPIES) {
            link.sender.send_relay_offer(offer.clone()).await;
        }
        last = Some((Instant::now(), offer.relays));
    }
}

/// Каналов между сервером и релеем (в каждом направлении): по ним идут пакеты всех клиентов.
pub const LINK_MIN: usize = 50;
pub const LINK_MAX: usize = 100;

/// Настройки набора «сервер — релей» (одни и те же на обеих сторонах).
pub fn link_options() -> MultiLinkOptions {
    let defaults = MultiLinkOptions::default();
    MultiLinkOptions { pool: PoolPolicy { min_active: LINK_MIN, max_total: LINK_MAX, ..defaults.pool }, ..defaults }
}

/// Любые настройки набора «сервер — релей»: порт знакомства — новый на каждую попытку, чтобы пара
/// портов, на которой фильтр уже видел «неверного» первого, не использовалась снова.
fn channel_options(options: MultiLinkOptions) -> MultiLinkOptions {
    MultiLinkOptions { relay_channel: true, ..options }
}

/// Подключение релея к серверу (сторона сервера): наборы каналов и разбор сообщений релея.
pub struct RelayLink {
    pub links: Vec<Arc<MultiLink>>,
    _tasks: Vec<AbortOnDrop>,
}

/// Подключает релей `relay_id` к реестру релеев: принимает его на порту знакомства сервера (как
/// клиента), а с `target` (белый IP релея и его порты знакомства) одновременно сам приходит к нему.
pub async fn connect(
    bootstrap: &Bootstrap,
    public_ip: IpAddr,
    server_id: Uuid,
    relay_id: Uuid,
    target: Option<(IpAddr, RangeInclusive<u16>)>,
    options: MultiLinkOptions,
) -> Result<RelayLink> {
    let name = peer_name(&relay_id);
    let mut discoveries = vec![(format!("релей {name}"), Discovery::VpsServer { public_ip, bootstrap: bootstrap.clone() })];
    if let Some((ip, knock_ports)) = target {
        anyhow::ensure!(!knock_ports.is_empty(), "пустой диапазон портов знакомства релея");
        discoveries.push((format!("к релею {name}"), Discovery::VpsDial { ip, knock_ports }));
    }
    // До старта: дырам релея сервер не шлёт разрешение релеев.
    bootstrap.relays.expect(&name);
    let mut result = RelayLink { links: Vec::new(), _tasks: Vec::new() };
    for (label, discovery) in discoveries {
        let (link, incoming) = MultiLink::start_discovery(&label, discovery, server_id, relay_id, channel_options(options)).await?;
        let link = Arc::new(link);
        let set = bootstrap.relays.attach(&name, Arc::downgrade(&link));
        result._tasks.push(listen_relay(bootstrap.clone(), name.clone(), set, &link, incoming));
        result.links.push(link);
    }
    log::info!("VPS-сервер: ждём релей {name}");
    Ok(result)
}

/// Задача одного набора каналов: живость и сообщения релея.
fn listen_relay(
    bootstrap: Bootstrap,
    name: String,
    set: usize,
    link: &Arc<MultiLink>,
    incoming: tokio::sync::mpsc::Receiver<crate::multilink::Incoming>,
) -> AbortOnDrop {
    let mut control = link.take_control().expect("приёмник служебных сообщений забираем один раз");
    let mut relayed = link.take_relayed().expect("приёмник пересланных пакетов забираем один раз");
    let link = Arc::downgrade(link);
    AbortOnDrop(tokio::spawn({
        async move {
            let _incoming = incoming;
            // Живость: счётчик полученных пакетов по всем дырам релея (keep-alive, служебные).
            let (mut received, mut heard) = (0u64, Instant::now() - SILENCE);
            let mut check = tokio::time::interval(LIVENESS_CHECK);
            loop {
                let message = tokio::select! {
                    message = control.recv() => match message {
                        Some(message) => message,
                        None => return,
                    },
                    Some(data) = relayed.recv() => {
                        bootstrap.relays.data(data);
                        continue;
                    }
                    _ = check.tick() => {
                        let Some(relay) = link.upgrade() else { return };
                        let now = relay.packet_totals().1;
                        if now != received {
                            (received, heard) = (now, Instant::now());
                        }
                        bootstrap.relays.set_alive(&name, set, relay.live_count() > 0 && heard.elapsed() <= SILENCE);
                        continue;
                    }
                };
                match message {
                    Control::RelayHello(hello) => {
                        let Ok(port) = u16::try_from(hello.bootstrap_port) else { continue };
                        // Без адреса в сообщении — адрес, с которого релей пришёл к нам.
                        let ip = hello.public_ip.parse().ok().or_else(|| {
                            link.upgrade()?.live_links().into_iter().find_map(|(_, addr)| addr).map(|a| a.ip())
                        });
                        if let Some(ip) = ip {
                            bootstrap.relays.set_public(&name, SocketAddr::new(ip, port));
                        }
                    }
                    Control::RelayKnock(knock) => {
                        if let Ok(from) = knock.from.parse() {
                            bootstrap.inject(&knock.packet, from, name.clone()).await;
                        }
                    }
                    Control::RelayReady(ready) => {
                        if let (Ok(token), Ok(port)) = (u16::try_from(ready.token), u16::try_from(ready.port)) {
                            bootstrap.relays.ready(token, port);
                        }
                    }
                    _ => {}
                }
            }
        }
    }))
}

// ---------------------------------------------------------------------------------------------
// Релей
// ---------------------------------------------------------------------------------------------

/// Настройки релея.
#[derive(Clone, Debug)]
pub struct RelayConfig {
    /// Порт знакомства сервера, к которому релей приходит сам.
    pub server: SocketAddr,
    pub my_id: Uuid,
    pub server_id: Uuid,
    /// Белый адрес релея для клиентов; `None` — сервер возьмёт адрес, с которого пришёл релей.
    pub public_ip: Option<IpAddr>,
    /// Порт знакомства релея для клиентов и порты сессий.
    pub bootstrap_port: u16,
    pub ports: RangeInclusive<u16>,
    /// Настройки каналов с сервером.
    pub options: MultiLinkOptions,
    /// `Some` — релей, кроме того что сам идёт к серверу, ждёт и сервер у себя; тогда `public_ip`
    /// обязателен.
    pub listen: Option<ListenConfig>,
}

/// Где релей ждёт сервер.
#[derive(Clone, Debug)]
pub struct ListenConfig {
    /// Порты знакомства: сервер стучится на случайный из них.
    pub knock_ports: RangeInclusive<u16>,
    /// Порты каналов; нужно не меньше `2 × max_total`.
    pub slot_ports: RangeInclusive<u16>,
}

/// Работающий релей: дроп останавливает его.
pub struct Relay {
    /// Наборы каналов с сервером: к нему и (с `listen`) от него.
    pub links: Vec<Arc<MultiLink>>,
    _task: AbortOnDrop,
}

/// Запускает релей: дыры к серверу, порт знакомства для клиентов, сессии по поручению сервера.
pub async fn start(config: RelayConfig) -> Result<Relay> {
    anyhow::ensure!(!config.ports.contains(&config.bootstrap_port), "порт знакомства {} внутри диапазона сессий", config.bootstrap_port);
    let boot = Arc::new(
        UdpSocket::bind(("0.0.0.0", config.bootstrap_port))
            .await
            .with_context(|| format!("не удалось занять порт знакомства {}", config.bootstrap_port))?,
    );
    let pool = PortPool::new(config.ports.clone());
    let mut discoveries = vec![("сервер", Discovery::VpsClient { server: config.server })];
    if let Some(listen) = &config.listen {
        let public_ip = config.public_ip.context("релею, ждущему сервер, нужен его белый IP")?;
        let bootstrap = Bootstrap::bind_range(listen.knock_ports.clone(), listen.slot_ports.clone()).await?;
        discoveries.push(("от сервера", Discovery::VpsServer { public_ip, bootstrap }));
    }
    let (control_tx, control) = tokio::sync::mpsc::channel(CONTROL_QUEUE);
    let (mut links, mut forwards) = (Vec::new(), Vec::new());
    let sessions = Sessions::default();
    for (label, discovery) in discoveries {
        let (link, incoming) =
            MultiLink::start_discovery(label, discovery, config.my_id, config.server_id, channel_options(config.options)).await?;
        let from = link.take_control().expect("приёмник служебных сообщений забираем один раз");
        forwards.push(AbortOnDrop(tokio::spawn(forward_control(from, incoming, control_tx.clone()))));
        let relayed = link.take_relayed().expect("приёмник пересланных пакетов забираем один раз");
        forwards.push(AbortOnDrop(tokio::spawn(deliver(relayed, sessions.clone()))));
        links.push(Arc::new(link));
    }
    log::info!(
        "vps-relay: сервер {}, порт знакомства {} ({}), сессии {}-{}",
        config.server,
        config.bootstrap_port,
        config.public_ip.map_or("адрес — как видит сервер".to_string(), |ip| ip.to_string()),
        config.ports.start(),
        config.ports.end()
    );
    let weak = links.iter().map(Arc::downgrade).collect();
    let task = tokio::spawn(serve(config, boot, pool, weak, sessions, control, forwards));
    Ok(Relay { links, _task: AbortOnDrop(task) })
}

/// Сводит служебные сообщения набора каналов в общую очередь; приёмник данных держим открытым.
async fn forward_control(
    mut from: tokio::sync::mpsc::Receiver<Control>,
    _incoming: tokio::sync::mpsc::Receiver<crate::multilink::Incoming>,
    to: tokio::sync::mpsc::Sender<Control>,
) {
    while let Some(message) = from.recv().await {
        if to.send(message).await.is_err() {
            return;
        }
    }
}

async fn serve(
    config: RelayConfig,
    boot: Arc<UdpSocket>,
    pool: Arc<PortPool>,
    links: Vec<Weak<MultiLink>>,
    sessions: Sessions,
    mut control: tokio::sync::mpsc::Receiver<Control>,
    _forwards: Vec<AbortOnDrop>,
) {
    let hello = RelayHello {
        public_ip: config.public_ip.map(|ip| ip.to_string()).unwrap_or_default(),
        bootstrap_port: u32::from(config.bootstrap_port),
    };
    let mut keepalive = tokio::time::interval(KEEPALIVE);
    // По каждому набору: сколько пакетов было ушло к прошлому тику и когда ушёл `RelayHello`.
    let mut sent: Vec<(u64, Option<Instant>)> = vec![(0, None); links.len()];
    let mut buf = [0u8; BUF];
    loop {
        let servers: Vec<Arc<MultiLink>> = links.iter().filter_map(Weak::upgrade).collect();
        // Говорим с сервером по набору, где больше живых каналов.
        let Some(server) = servers.iter().max_by_key(|l| l.live_count()) else { return };
        tokio::select! {
            received = boot.recv_from(&mut buf) => {
                let Ok((n, from)) = received else { continue };
                if n > NAME_LEN && n <= 1500 {
                    let knock = RelayKnock { packet: buf[..n].to_vec(), from: from.to_string() };
                    match server.send_control(Control::RelayKnock(knock)).await {
                        Ok(slot) => log::debug!("знакомство от {from} ({n} байт) — серверу по дыре {slot}"),
                        Err(e) => log::warn!("знакомство от {from} серверу не передано: {e:#}"),
                    }
                }
            }
            message = control.recv() => match message {
                Some(Control::RelayReply(reply)) => {
                    if let Ok(to) = reply.to.parse::<SocketAddr>() {
                        let _ = boot.send_to(&reply.packet, to).await;
                    }
                }
                Some(Control::RelayOpen(open)) => {
                    let Ok(token) = u16::try_from(open.token) else { continue };
                    match lease_and_bind(&pool).await {
                        Ok((lease, front)) => {
                            let port = lease.port();
                            log::info!("канал клиента {}: порт {port}", open.token);
                            let (to_client, from_server) = mpsc::channel(SESSION_QUEUE);
                            sessions.lock().unwrap().insert(token, to_client);
                            tokio::spawn(forward(front, lease, token, links.clone(), from_server, sessions.clone()));
                            let _ = server.send_control(Control::RelayReady(RelayReady { token: open.token, port: u32::from(port) })).await;
                        }
                        Err(e) => log::warn!("канал клиента {}: {e:#}", open.token),
                    }
                }
                Some(_) => {}
                None => return,
            },
            _ = keepalive.tick() => {
                // Каждому набору свой keep-alive: сервер судит о живости по пакетам. Не нужен, если
                // за период и так что-то ушло; порт знакомства напоминаем всё равно — при
                // подключении и раз в `HELLO_EVERY`.
                for (server, (sent, hello_at)) in servers.iter().zip(sent.iter_mut()) {
                    let idle = server.packet_totals().0 == *sent;
                    if (idle || hello_at.is_none_or(|t| t.elapsed() >= HELLO_EVERY))
                        && server.send_control(Control::RelayHello(hello.clone())).await.is_ok()
                    {
                        *hello_at = Some(Instant::now());
                    }
                    *sent = server.packet_totals().0;
                }
            }
        }
    }
}

/// Каналы клиентов на релее: token → очередь пакетов клиенту.
type Sessions = Arc<Mutex<HashMap<u16, mpsc::Sender<Packet>>>>;

/// Раскладывает пакеты сервера по каналам клиентов.
async fn deliver(mut relayed: mpsc::Receiver<Relayed>, sessions: Sessions) {
    while let Some(data) = relayed.recv().await {
        if let Some(to_client) = sessions.lock().unwrap().get(&data.token) {
            let _ = to_client.try_send(data.packet);
        }
    }
}

/// Канал клиента: пакеты клиента — серверу кадрами, пакеты сервера — клиенту.
async fn forward(
    front: UdpSocket,
    _lease: PortLease,
    token: u16,
    links: Vec<Weak<MultiLink>>,
    mut from_server: mpsc::Receiver<Packet>,
    sessions: Sessions,
) {
    let mut buf = [0u8; BUF];
    let mut client: Option<SocketAddr> = None;
    let idle = tokio::time::sleep(SESSION_IDLE);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            received = front.recv_from(&mut buf) => {
                let Ok((n, from)) = received else { continue };
                // Адрес клиента — откуда пришёл последний пакет (у клиента может смениться маппинг).
                client = Some(from);
                let best = links.iter().filter_map(Weak::upgrade).max_by_key(|l| l.live_count());
                if let Some(server) = best {
                    let _ = server.send_relayed(token, &buf[..n]).await;
                }
            }
            // `None` — канал с этим номером заменён новым (перезапуск сервера).
            packet = from_server.recv() => match packet {
                Some(packet) => {
                    if let Some(client) = client {
                        let _ = front.send_to(&packet, client).await;
                    }
                }
                None => return,
            },
            _ = &mut idle => break,
        }
        idle.as_mut().reset(tokio::time::Instant::now() + SESSION_IDLE);
    }
    log::debug!("канал клиента {token}: простой, закрыт");
    sessions.lock().unwrap().remove(&token);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Канал клиента без пакетов дольше `SESSION_IDLE` убирается и на сервере, и на релее.
    #[tokio::test(start_paused = true)]
    async fn idle_client_channels_are_forgotten() {
        let bind = || UdpSocket::bind(("127.0.0.1", 0));

        let relays = Arc::new(Relays::default());
        let (to_hole, from_relay) = mpsc::channel(1);
        relays.inner.lock().unwrap().sessions.insert(7, to_hole);
        let server_side = tokio::spawn(pump(relays.clone(), "релей".to_string(), 7, bind().await.unwrap(), from_relay));

        let sessions = Sessions::default();
        let (to_client, from_server) = mpsc::channel(1);
        sessions.lock().unwrap().insert(7, to_client);
        let (lease, front) = lease_and_bind(&PortPool::new(29000..=29099)).await.unwrap();
        let relay_side = tokio::spawn(forward(front, lease, 7, Vec::new(), from_server, sessions.clone()));

        tokio::time::sleep(SESSION_IDLE - Duration::from_secs(1)).await;
        assert_eq!((relays.inner.lock().unwrap().sessions.len(), sessions.lock().unwrap().len()), (1, 1));
        tokio::time::sleep(Duration::from_secs(2)).await;
        server_side.await.unwrap();
        relay_side.await.unwrap();
        assert_eq!((relays.inner.lock().unwrap().sessions.len(), sessions.lock().unwrap().len()), (0, 0));
    }
}
