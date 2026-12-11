//! VPS-режим: у сервера белый IP, пробивать ничего не нужно.
//!
//! Клиент заранее знает `ip:порт знакомства` сервера. Никаких STUN, MQTT и окон пробива: клиент
//! спрашивает, сервер отвечает «твоя дыра k — мой порт P, сессия S», клиент идёт на этот порт.
//!
//! **Набор дыр динамический** (`PLAN-dynamic-holes-relay.md`): дыра «поработала — умерла». Номер
//! дыры (`SlotId`) монотонный, назначает его клиент, и он не переиспользуется. Клиент — координатор:
//! `Manager` раз в секунду зовёт `holes::plan` и открывает новые дыры или сливает старые и плохие;
//! сервер реактивный: на запрос знакомства с новым номером он заводит дыру (`ServerHole`).
//!
//! **Порт знакомства**: запрос начинается с открытого имени клиента (`auth::peer_name`); чужое имя
//! сервер молча отбрасывает. На подписанный запрос клиента по дыре k (его запись `Rendezvous` с
//! сессией) сервер отвечает записью своей дыры k, когда она готова. Состояние знакомства клиента
//! держит его актор `ClientActor`; дыры сообщают ему о себе через канал. Недавно закрытые номера
//! актор помнит, чтобы запоздалый запрос не воскресил дыру.
//!
//! Задача **дыры сервера** (один проход):
//!
//! ```text
//!   Listening: порт P из банка и сессия S; запись (P, S) — актору порта знакомства
//!        │
//!   Accepting: ждём на P первый подписанный пакет клиента (не дольше PUNCH_WINDOW)
//!        │
//!   Connected: дыра в реестре (SlotBase::hold), пока не потеряна и не слита (Drain) → конец
//! ```
//!
//! Задача **дыры клиента** (один проход):
//!
//! ```text
//!   Asking: новый локальный сокет и сессия C; раз в секунду шлём запрос на порт знакомства
//!        │ ответ сервера (P, S)
//!   Connecting(P, S): стучимся на P (запросы продолжаются); ответ сменился — идём на новый
//!        │
//!   Connected: дыра в реестре, пока не потеряна и не слита → конец; Manager откроет замену
//! ```
//!
//! Слив (`Drain`) — в `multilink::SlotBase::hold`: любая сторона, признавшая дыру плохой или
//! просроченной, помечает её `Draining` (данные по ней больше не шлёт), сообщает пиру `Drain`
//! по нескольким дырам, ещё ~2 с принимает и закрывает; порт возвращается в банк.
//!
//! **Релеи** (`vps-relay`, необязательно, модуль `relay`): для клиента релей — ещё один такой же
//! сервер, поток делится по дырам между двумя адресами. Релей сам приходит к серверу как VPS-клиент
//! по своему GUID (`relays.txt` сервера) и сообщает свой порт знакомства (`RelayHello`); сервер
//! никуда не ходит. Раз в минуту сервер шлёт каждому клиенту `RelayOffer` — порты знакомства
//! подключённых релеев и долю дыр (действует `RELAY_VALID`); пока разрешения нет, клиент ходит
//! только напрямую. Знакомство через релей: клиент стучится на порт знакомства релея, релей
//! передаёт запрос серверу (`RelayKnock`, ключей клиентов он не знает), сервер заводит дыру на
//! своём порту P и поручает релею сессию (`RelayOpen` → `RelayReady` с портом релея Q); ответ
//! клиенту («твоя дыра — `релей:Q`») уходит через релей (`RelayReply`). Дальше релей перекладывает
//! пакеты Q ↔ `сервер:P`, подпись — сквозная клиент ↔ сервер.
//!
//! Обмен на порту знакомства — обычный `PeerMessage::Lite` с `Rendezvous` внутри (номер дыры — в
//! записи), подписанный и замаскированный ключами знакомства из секрета пары
//! (`auth::PairSecret::bootstrap_keys`); сама запись тоже подписана. Без полного GUID обеих
//! сторон такой пакет не подделать.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::auth::{peer_name, PairSecret, RecvKeys, SendKeys};
use crate::codec;
use crate::holes::{plan, Action, PoolPolicy};
use crate::multilink::{jittered, send_command, AbortOnDrop, HoleCmd, HoleFactory, SlotBase, SlotId, SlotPhase};
use crate::port_pool::{PortLease, PortPool};
use crate::proto::{lite, peer_message, Lite, PeerMessage, Rendezvous};
use crate::punch::{self, PeerIdentity, PunchConfig};
use crate::rendezvous::{self, PeerSession};

/// Порт знакомства по умолчанию и диапазон портов слотов (10 000 портов вместе с ним).
pub const DEFAULT_BOOTSTRAP_PORT: u16 = 40000;
pub const DEFAULT_SLOT_PORTS: RangeInclusive<u16> = 40001..=49999;

/// Как часто клиент повторяет запрос, пока слот не залинкован.
const ASK_INTERVAL: Duration = Duration::from_secs(1);

/// Длина открытого имени клиента перед запросом знакомства (`auth::peer_name`).
const NAME_LEN: usize = 8;

/// Сколько клиент ждёт свою дыру (ответ сервера и пробив), а сервер — клиента на выданном порту.
/// Дольше не ждём: бывает, что ответы по новой паре портов не доходят, тогда нужна другая дыра.
const PUNCH_WINDOW: Duration = Duration::from_secs(30);

/// Сколько клиент ждёт, пока дыра откроется (ответ сервера и пробив), прежде чем бросить её и открыть
/// другую: бывает, что по новой паре портов ответы не доходят.
const OPEN_TIMEOUT: Duration = Duration::from_secs(12);
/// Сколько прямых дыр подряд не открылись, чтобы считать прямой путь недоступным: новые дыры идут
/// через релей (если он разрешён), чтобы набор не вымер, пока доля релейных уже «выполнена».
const DIRECT_FAIL_LIMIT: u32 = 3;
/// Пока прямой путь считается недоступным, каждая такая по счёту новая дыра — пробная, напрямую.
const DIRECT_PROBE_EVERY: u32 = 4;

/// Сколько недавно закрытых номеров дыр помнит актор клиента (запоздалый запрос их не воскресит).
const CLOSED_MEMORY: usize = 256;

/// Клиент молчит (ни запросов знакомства, ни пакетов по дырам) дольше — сервер забывает его целиком
/// (дыры, закрытые номера, время запуска) и ждёт знакомства с нуля. Keep-alive идёт каждые 2..10 с.
const CLIENT_SILENCE: Duration = Duration::from_secs(20);

/// Как часто дыра сообщает актору, когда от клиента был последний пакет.
/// Не чаще раза в это время пишем в лог об отброшенных запросах прошлого экземпляра.
const STALE_LOG_EVERY: Duration = Duration::from_secs(10);

const HEARD_INTERVAL: Duration = Duration::from_secs(2);

/// Как часто менеджер набора зовёт политику.
const MANAGE_INTERVAL: Duration = Duration::from_secs(1);

/// Очередь команд листенера (регистрация и снятие клиентов).
const COMMAND_QUEUE: usize = 16;

/// Очередь запросов знакомства к актору клиента: запросов ~по одному в секунду на слот.
const KNOCK_QUEUE: usize = 64;

/// Сколько пустых пакетов сервер шлёт на исходящий порт сессии релея, чтобы начать поток первым.
const PRIME_PACKETS: usize = 3;

/// Сколько раз пробуем занять случайный порт из диапазона, прежде чем сдаться.
const BIND_ATTEMPTS: usize = 64;

/// Адрес VPS-сервера: `ip:порт` или просто `ip` (тогда порт знакомства по умолчанию).
pub fn parse_server(value: &str) -> Option<SocketAddr> {
    let value = value.trim();
    value.parse().ok().or_else(|| Some(SocketAddr::new(value.parse().ok()?, DEFAULT_BOOTSTRAP_PORT)))
}

/// Случайный порт из непустого диапазона.
fn random_port(ports: &RangeInclusive<u16>) -> u16 {
    let span = u32::from(ports.end().saturating_sub(*ports.start())) + 1;
    let [a, b, c, d, ..] = Uuid::new_v4().into_bytes();
    // Остаток меньше `span` ≤ 65536, поэтому в u16 помещается.
    ports.start() + (u32::from_le_bytes([a, b, c, d]) % span) as u16
}

/// Вести ли новую дыру через релей: держим долю `share` % среди дыр набора (`relayed` из `total`).
fn relay_wanted(share: u8, relayed: usize, total: usize) -> bool {
    relayed * 100 < usize::from(share.min(100)) * (total + 1)
}

/// Общее для обеих сторон: кто мы, кто пир, секрет пары.
#[derive(Clone)]
pub(crate) struct Pair {
    pub my_peer_id: Uuid,
    pub peer_id: Uuid,
    pub secret: PairSecret,
}

impl Pair {
    fn identity(&self, slot: crate::multilink::SlotId, my_session: Uuid, peer_session: Uuid) -> PeerIdentity {
        PeerIdentity {
            session_id: my_session,
            peer_session_id: peer_session,
            my_peer_id: self.my_peer_id,
            peer_id: self.peer_id,
            slot,
            pair: self.secret.clone(),
        }
    }

    /// Наша подписанная запись слота.
    /// `started_ms` — время запуска процесса клиента (мс Unix; у сервера `0`): по его росту
    /// сервер узнаёт, что клиент перезапущен и его прошлые дыры мертвы.
    fn record(&self, slot: crate::multilink::SlotId, session: Uuid, endpoint: SocketAddr, started_ms: u64) -> Rendezvous {
        rendezvous::our_record(&self.secret, self.my_peer_id, slot, session, &[endpoint], started_ms)
    }
}

fn wrap(record: Rendezvous) -> PeerMessage {
    let slot = record.slot;
    PeerMessage { body: Some(peer_message::Body::Lite(Lite { slot, payload: Some(lite::Payload::Rendezvous(record)), pid: None })) }
}

/// Достаёт запись дыры пира (подпись пакета и записи проверены); всё остальное — `None`.
fn unwrap(data: &[u8], keys: &mut RecvKeys, pair: &Pair) -> Option<PeerSession> {
    let msg = codec::decode(data.to_vec(), keys)?;
    let Some(peer_message::Body::Lite(Lite { payload: Some(lite::Payload::Rendezvous(r)), .. })) = msg.body else {
        return None;
    };
    rendezvous::peer_session_from(&r, &pair.secret, pair.peer_id).ok()
}

/// Занимает порт из банка и привязывает к нему сокет. Если привязка не удалась (порт занят
/// чужой службой), порт возвращается в банк и берётся следующий.
async fn lease_and_bind(ports: &Arc<PortPool>) -> Result<(PortLease, UdpSocket)> {
    for _ in 0..BIND_ATTEMPTS {
        let lease = ports.lease().context("банк портов слотов исчерпан")?;
        if let Ok(socket) = UdpSocket::bind(("0.0.0.0", lease.port())).await {
            return Ok((lease, socket));
        }
    }
    anyhow::bail!("не удалось занять порт из банка за {BIND_ATTEMPTS} попыток")
}

// ---------------------------------------------------------------------------------------------
// Сервер
// ---------------------------------------------------------------------------------------------

/// Порт знакомства процесса: один сокет на всех клиентов. Актор-листенер раздаёт запросы по
/// открытому имени клиента; таблица «имя → канал» живёт только в его задаче, блокировок нет.
#[derive(Clone)]
pub struct Bootstrap {
    commands: mpsc::Sender<Command>,
    /// Первый порт знакомства: с него уходит то, что не отвечает на конкретный запрос.
    socket: Arc<UdpSocket>,
    ports: Arc<PortPool>,
    /// Релеи процесса: кто подключён, их порты знакомства, поручения сессий (`relay::Relays`).
    relays: Arc<relay::Relays>,
}

impl std::fmt::Debug for Bootstrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bootstrap(порт {})", self.port())
    }
}

enum Command {
    Register { name: String, token: Uuid, knocks: mpsc::Sender<Knock> },
    Unregister { name: String, token: Uuid },
    /// Запрос знакомства клиента `name`, пришедший через релей.
    Inject { name: String, knock: Knock },
}

/// Регистрация клиента: общий сокет для ответов, канал его запросов и страж, который снимает
/// клиента с порта знакомства при дропе.
pub(crate) struct Registration {
    socket: Arc<UdpSocket>,
    knocks: mpsc::Receiver<Knock>,
    guard: Unregistration,
}

pub(crate) struct Unregistration {
    commands: mpsc::Sender<Command>,
    name: String,
    token: Uuid,
}

impl Drop for Unregistration {
    fn drop(&mut self) {
        let _ = self.commands.try_send(Command::Unregister { name: std::mem::take(&mut self.name), token: self.token });
    }
}

impl Bootstrap {
    /// Занимает порт знакомства и запускает листенер (один на процесс). `ports` — банк портов
    /// слотов, общий для всех клиентов; порт знакомства в него входить не может.
    pub async fn bind(port: u16, ports: RangeInclusive<u16>) -> Result<Self> {
        Self::bind_range(port..=port, ports).await
    }

    /// То же, но знакомство — на любом порту из `listen`: клиент стучится на случайный из них.
    pub async fn bind_range(listen_ports: RangeInclusive<u16>, ports: RangeInclusive<u16>) -> Result<Self> {
        anyhow::ensure!(
            listen_ports.start() > ports.end() || listen_ports.end() < ports.start(),
            "порты знакомства {listen_ports:?} пересекаются с диапазоном слотов {ports:?}"
        );
        let mut sockets = Vec::new();
        for port in listen_ports.clone() {
            let socket = UdpSocket::bind(("0.0.0.0", port)).await.with_context(|| format!("не удалось занять порт знакомства {port}"))?;
            sockets.push(Arc::new(socket));
        }
        let socket = sockets.first().context("пустой диапазон портов знакомства")?.clone();
        let (commands, commands_rx) = mpsc::channel(COMMAND_QUEUE);
        log::info!("VPS-сервер: порты знакомства {}-{}", listen_ports.start(), listen_ports.end());
        tokio::spawn(listen(sockets, commands_rx));
        Ok(Self { commands, socket, ports: PortPool::new(ports), relays: Arc::new(relay::Relays::default()) })
    }

    /// Доля новых дыр клиентов через подключённые релеи, % (по умолчанию `relay::DEFAULT_SHARE`).
    pub fn with_relay_share(self, share: u8) -> Self {
        self.relays.set_share(share);
        self
    }

    /// Релеи процесса для статуса службы: кто, где, на связи ли, его дыры к серверу.
    pub fn relays_status(&self) -> Vec<relay::RelayInfo> {
        self.relays.status()
    }

    /// Запрос знакомства, пришедший через релей `relay`: дальше — как пришедший напрямую.
    async fn inject(&self, packet: &[u8], from: SocketAddr, relay: String) {
        if packet.len() <= NAME_LEN {
            return;
        }
        let Ok(name) = std::str::from_utf8(&packet[..NAME_LEN]) else { return };
        let knock = Knock { packet: packet[NAME_LEN..].to_vec(), from, via: Some(relay), socket: None };
        let _ = self.commands.send(Command::Inject { name: name.to_string(), knock }).await;
    }

    /// Банк портов слотов процесса.
    pub fn ports(&self) -> Arc<PortPool> {
        self.ports.clone()
    }

    /// Порт, на котором слушает процесс.
    pub fn port(&self) -> u16 {
        self.socket.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    async fn register(&self, name: String) -> Registration {
        let (knocks_tx, knocks) = mpsc::channel(KNOCK_QUEUE);
        let token = Uuid::new_v4();
        let _ = self.commands.send(Command::Register { name: name.clone(), token, knocks: knocks_tx }).await;
        Registration {
            socket: self.socket.clone(),
            knocks,
            guard: Unregistration { commands: self.commands.clone(), name, token },
        }
    }
}

/// Настройки сервера одного клиента.
pub(crate) struct ServerConfig {
    pub public_ip: IpAddr,
    pub pair: Pair,
    pub bootstrap: Bootstrap,
    pub pool: PoolPolicy,
}

/// Запрос знакомства, уже отделённый от открытого имени клиента.
struct Knock {
    packet: Vec<u8>,
    from: SocketAddr,
    /// Пришёл через релей (его имя): ответ — через него же, дыра — сессией на нём.
    via: Option<String>,
    /// Сокет порта знакомства, на который пришёл запрос: отвечаем с него же.
    socket: Option<Arc<UdpSocket>>,
}

/// Сообщения дыр сервера актору своего клиента.
enum HoleMsg {
    /// Дыра заняла порт: что отвечать на знакомство.
    Offer { slot: SlotId, epoch: u32, record: Rendezvous },
    /// Задача дыры закончилась. `retry` — по нашей вине (не нашёлся порт): номер не «закрыт»,
    /// следующий запрос клиента заведёт дыру заново.
    Ended { slot: SlotId, epoch: u32, retry: bool },
    /// Последний валидный пакет клиента по живой дыре пришёл в `at`.
    Heard { at: Instant },
}

/// Регистрирует клиента на общем порту знакомства и запускает его актор (он заводит дыры).
pub(crate) async fn start_server(label: &crate::label::Label, config: ServerConfig, factory: HoleFactory) -> Result<Vec<AbortOnDrop>> {
    let name = peer_name(&config.pair.peer_id);
    let Registration { socket, knocks, guard } = config.bootstrap.register(name.clone()).await;
    log::info!("{label}VPS-сервер: клиент {name} на порту знакомства {}", config.bootstrap.port());

    let (send, recv) = config.pair.secret.bootstrap_keys();
    let (msg_tx, msg_rx) = mpsc::unbounded_channel();
    let relays = config.bootstrap.relays.clone();
    let is_relay = relays.is_relay(&name);
    let actor = ClientActor {
        socket,
        relays: relays.clone(),
        pair: config.pair,
        send,
        recv,
        public_ip: config.public_ip,
        ports: config.bootstrap.ports(),
        factory: factory.clone(),
        msg_tx,
        holes: HashMap::new(),
        // С запасом на сливаемые дыры: клиент открывает замену, пока старая ещё закрывается.
        core: KnockCore::new(config.pool.max_total * 2),
        stale_logged: None,
    };
    let mut tasks = vec![AbortOnDrop(tokio::spawn(actor.run(knocks, msg_rx, guard)))];
    // Клиентам — разрешение релеев; самим релеям — нет.
    if !is_relay {
        tasks.push(AbortOnDrop(tokio::spawn(relay::announce(relays, factory.registry.clone()))));
    }
    Ok(tasks)
}

/// Читает один порт знакомства и отдаёт запросы с открытым именем клиента листенеру.
async fn read_knocks(socket: Arc<UdpSocket>, knocks: mpsc::Sender<(String, Knock)>) {
    let mut buf = [0u8; 1500];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
        if n <= NAME_LEN {
            continue;
        }
        let Ok(name) = std::str::from_utf8(&buf[..NAME_LEN]) else { continue };
        let knock = Knock { packet: buf[NAME_LEN..n].to_vec(), from, via: None, socket: Some(socket.clone()) };
        if knocks.send((name.to_string(), knock)).await.is_err() {
            return;
        }
    }
}

/// Листенер портов знакомства: команды регистрации и раздача запросов по открытому имени.
async fn listen(sockets: Vec<Arc<UdpSocket>>, mut commands: mpsc::Receiver<Command>) {
    let mut clients: HashMap<String, (Uuid, mpsc::Sender<Knock>)> = HashMap::new();
    let (knocks_tx, mut incoming) = mpsc::channel(KNOCK_QUEUE);
    // Читатели портов живут, пока жив листенер.
    let _readers: Vec<AbortOnDrop> =
        sockets.into_iter().map(|socket| AbortOnDrop(tokio::spawn(read_knocks(socket, knocks_tx.clone())))).collect();
    loop {
        tokio::select! {
            Some((name, knock)) = incoming.recv() => {
                if let Some((_, knocks)) = clients.get(&name) {
                    let _ = knocks.try_send(knock);
                }
            }
            command = commands.recv() => match command {
                Some(Command::Inject { name, knock }) => {
                    if let Some((_, knocks)) = clients.get(&name) {
                        let _ = knocks.try_send(knock);
                    }
                }
                Some(Command::Register { name, token, knocks }) => {
                    clients.insert(name, (token, knocks));
                }
                Some(Command::Unregister { name, token }) => {
                    if clients.get(&name).is_some_and(|(current, _)| *current == token) {
                        clients.remove(&name);
                    }
                }
                None => return,
            }
        }
    }
}

/// Решение по запросу знакомства.
#[derive(Debug, PartialEq)]
enum KnockAction {
    /// Запрос не по делу — отбросить молча.
    Ignore,
    /// Запрос прошлого экземпляра клиента: его время запуска (`started_ms`) меньше запомненного
    /// (`known_ms`). Бывает у перезапущенного клиента с отстающими часами (роутер без RTC).
    Stale { started_ms: u64, known_ms: u64 },
    /// Дыра с таким номером и сессией уже есть — ответить её записью, если готова.
    Existing,
    /// Завести дыру (`replace` — прошлая дыра с этим номером брошена клиентом и ей на смену).
    Spawn { epoch: u32, replace: bool },
}

#[derive(Debug, PartialEq)]
struct KnockDecision {
    /// Клиент перезапущен (время запуска в запросе выросло): все его прошлые дыры закрыть до `action`.
    restarted: bool,
    action: KnockAction,
}

/// Решения сервера по запросам знакомства одного клиента — чистое ядро без сети и задач (оболочка —
/// `ClientActor`): какие дыры заводить, какие запросы отбрасывать, когда клиент перезапущен.
struct KnockCore {
    /// Дыры клиента: номер → (эпоха заведения, сессия клиента).
    holes: HashMap<SlotId, (u32, Uuid)>,
    /// Недавно закрытые (номер, сессия клиента): запоздалый запрос их не воскрешает.
    closed: VecDeque<(SlotId, Uuid)>,
    next_epoch: u32,
    max_holes: usize,
    /// Время запуска процесса клиента по его последнему запросу (`0` — ещё не знаем).
    client_started: u64,
    /// Когда в последний раз слышали клиента (принятый запрос или пакет по дыре).
    heard_at: Instant,
}

impl KnockCore {
    fn new(max_holes: usize) -> Self {
        Self { holes: HashMap::new(), closed: VecDeque::new(), next_epoch: 0, max_holes, client_started: 0, heard_at: Instant::now() }
    }

    /// По дыре пришёл пакет клиента в `at`.
    fn heard(&mut self, at: Instant) {
        self.heard_at = self.heard_at.max(at);
    }

    /// Клиент молчит дольше `CLIENT_SILENCE` — забыть его целиком. `true`, если было что забывать
    /// (тогда оболочка закрывает и задачи дыр).
    fn reset_if_silent(&mut self, now: Instant) -> bool {
        let known = self.client_started != 0 || !self.holes.is_empty();
        if !known || now.saturating_duration_since(self.heard_at) <= CLIENT_SILENCE {
            return false;
        }
        self.holes.clear();
        self.closed.clear();
        self.client_started = 0;
        true
    }

    fn knock(&mut self, slot: SlotId, session: Uuid, started_ms: u64) -> KnockDecision {
        let mut restarted = false;
        if started_ms > self.client_started {
            restarted = self.client_started != 0;
            if restarted {
                self.holes.clear();
            }
            self.closed.clear();
            self.client_started = started_ms;
        } else if started_ms != 0 && started_ms < self.client_started {
            // Запоздалый запрос прошлого экземпляра клиента (молчание клиента не прерывает).
            return KnockDecision { restarted: false, action: KnockAction::Stale { started_ms, known_ms: self.client_started } };
        }
        self.heard_at = Instant::now();
        let ignore = |restarted| KnockDecision { restarted, action: KnockAction::Ignore };
        if self.closed.contains(&(slot, session)) {
            return ignore(restarted);
        }
        let replace = match self.holes.get(&slot) {
            Some(&(_, known)) if known == session => return KnockDecision { restarted, action: KnockAction::Existing },
            Some(_) => true,
            None => {
                if self.holes.len() >= self.max_holes {
                    return ignore(restarted);
                }
                false
            }
        };
        self.next_epoch = self.next_epoch.wrapping_add(1);
        self.holes.insert(slot, (self.next_epoch, session));
        KnockDecision { restarted, action: KnockAction::Spawn { epoch: self.next_epoch, replace } }
    }

    /// Задача дыры закончилась. `true` — это текущая дыра номера (а не вытесненная прошлая).
    /// `retry` — по нашей вине (не нашёлся порт): номер не «закрыт», следующий запрос заведёт дыру заново.
    fn on_ended(&mut self, slot: SlotId, epoch: u32, retry: bool) -> bool {
        let Some(&(current, session)) = self.holes.get(&slot) else { return false };
        if current != epoch {
            return false;
        }
        self.holes.remove(&slot);
        if !retry {
            self.closed.push_back((slot, session));
            if self.closed.len() > CLOSED_MEMORY {
                self.closed.pop_front();
            }
        }
        true
    }
}

/// Дыра клиента на сервере: что отвечать на знакомство и задача дыры.
struct ServerHoleRec {
    epoch: u32,
    offer: Option<Rendezvous>,
    _task: AbortOnDrop,
}

/// Владелец состояния клиента на сервере: его дыры, ответы на знакомство, недавно закрытые номера.
/// Блокировок нет: состояние меняет только эта задача, дыры пишут ей через канал.
struct ClientActor {
    socket: Arc<UdpSocket>,
    /// Релеи процесса: через них — ответы на знакомство и сессии дыр, пришедших через релей.
    relays: Arc<relay::Relays>,
    pair: Pair,
    send: SendKeys,
    recv: RecvKeys,
    public_ip: IpAddr,
    ports: Arc<PortPool>,
    factory: HoleFactory,
    msg_tx: mpsc::UnboundedSender<HoleMsg>,
    holes: HashMap<SlotId, ServerHoleRec>,
    /// Решения по запросам знакомства (чистое ядро).
    core: KnockCore,
    /// Когда последний раз писали в лог о запросе прошлого экземпляра (раз в `STALE_LOG_EVERY`).
    stale_logged: Option<Instant>,
}

impl ClientActor {
    async fn run(mut self, mut knocks: mpsc::Receiver<Knock>, mut messages: mpsc::UnboundedReceiver<HoleMsg>, _registration: Unregistration) {
        let mut silence = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                knock = knocks.recv() => match knock {
                    Some(knock) => self.knock(knock).await,
                    None => return,
                },
                Some(message) = messages.recv() => self.on_message(message),
                _ = silence.tick() => self.forget_if_silent(),
            }
        }
    }

    /// Клиент молчит дольше `CLIENT_SILENCE`: забываем его целиком, чтобы он начал знакомство с нуля.
    fn forget_if_silent(&mut self) {
        let holes = self.holes.len();
        if self.core.reset_if_silent(Instant::now()) {
            self.holes.clear();
            log::info!("клиент молчит больше {CLIENT_SILENCE:?}: сбрасываем его (дыр: {holes}), ждём знакомства заново");
        }
    }

    fn on_message(&mut self, message: HoleMsg) {
        match message {
            HoleMsg::Offer { slot, epoch, record } => {
                if let Some(hole) = self.holes.get_mut(&slot).filter(|h| h.epoch == epoch) {
                    hole.offer = Some(record);
                }
            }
            HoleMsg::Heard { at } => self.core.heard(at),
            HoleMsg::Ended { slot, epoch, retry } => {
                if self.core.on_ended(slot, epoch, retry) {
                    self.holes.remove(&slot);
                }
            }
        }
    }

    /// Запрос клиента по дыре k: новый номер — заводим дыру; в ответ — запись дыры, когда готова.
    async fn knock(&mut self, knock: Knock) {
        let Some(request) = unwrap(&knock.packet, &mut self.recv, &self.pair) else { return };
        let slot = request.slot;
        let decision = self.core.knock(slot, request.session_id, request.registered_at_unix_ms);
        if decision.restarted && !self.holes.is_empty() {
            // Клиент перезапущен: его прошлые дыры мертвы, не ждём тайм-аута потери.
            log::info!("клиент перезапущен: закрываем его прошлые дыры ({})", self.holes.len());
            self.holes.clear();
        }
        match decision.action {
            KnockAction::Ignore => return,
            KnockAction::Stale { started_ms, known_ms } => {
                if self.stale_logged.is_none_or(|at| at.elapsed() >= STALE_LOG_EVERY) {
                    self.stale_logged = Some(Instant::now());
                    log::warn!(
                        "запрос знакомства отброшен: время запуска клиента {started_ms} меньше запомненного {known_ms} \
                         (часы клиента отстают или это запоздалый запрос прошлого экземпляра); сброс — после {CLIENT_SILENCE:?} тишины"
                    );
                }
                return;
            }
            KnockAction::Existing => {}
            KnockAction::Spawn { epoch, replace } => {
                if replace {
                    // Тот же номер с новой сессией: так делает прошлая версия клиента (фиксированные
                    // слоты 0..9 перерегистрируются после потери дыры). Прошлая дыра брошена.
                    log::debug!("знакомство: дыра {slot} перерегистрирована клиентом {}, новая сессия {}", knock.from, request.session_id);
                    if let Some(mut old) = self.holes.remove(&slot) {
                        // Дожидаемся конца старой задачи: её уборка (реестр, команды, фазы) не должна
                        // задеть новую дыру с тем же номером.
                        old._task.0.abort();
                        let _ = (&mut old._task.0).await;
                    }
                } else {
                    log::debug!("знакомство: дыра {slot}, клиент {}, сессия {}", knock.from, request.session_id);
                }
                self.spawn_hole(slot, epoch, request.session_id, knock.via.clone());
            }
        }
        if let Some(offer) = self.holes.get(&slot).and_then(|h| h.offer.clone()) {
            let packet = codec::encode(&wrap(offer), &self.send);
            match &knock.via {
                Some(relay) => self.relays.reply(relay, knock.from, packet).await,
                None => {
                    let _ = knock.socket.as_ref().unwrap_or(&self.socket).send_to(&packet, knock.from).await;
                }
            }
        }
    }

    fn spawn_hole(&mut self, slot: SlotId, epoch: u32, client_session: Uuid, via: Option<String>) {
        let hole = ServerHole {
            relay: via.map(|name| (self.relays.clone(), name)),
            public_ip: self.public_ip,
            ports: self.ports.clone(),
            pair: self.pair.clone(),
            messages: self.msg_tx.clone(),
            epoch,
            base: self.factory.make(slot, true, true),
        };
        let task = AbortOnDrop(tokio::spawn(hole.run(client_session)));
        self.holes.insert(slot, ServerHoleRec { epoch, offer: None, _task: task });
    }
}

/// Раз в `HEARD_INTERVAL` сообщает актору клиента, когда по дыре был последний пакет пира.
async fn report_heard(last_seen: Arc<Mutex<Instant>>, messages: mpsc::UnboundedSender<HoleMsg>) {
    loop {
        tokio::time::sleep(HEARD_INTERVAL).await;
        let at = *last_seen.lock().unwrap();
        if messages.send(HoleMsg::Heard { at }).is_err() {
            return;
        }
    }
}

/// Рабочая задача одной дыры сервера (один проход, потом дыра не возвращается).
struct ServerHole {
    /// Дыра через релей (реестр и имя релея): клиенту — порт сессии на релее, а не наш.
    relay: Option<(Arc<relay::Relays>, String)>,
    public_ip: IpAddr,
    ports: Arc<PortPool>,
    pair: Pair,
    messages: mpsc::UnboundedSender<HoleMsg>,
    epoch: u32,
    base: SlotBase,
}

impl ServerHole {
    async fn run(mut self, client: Uuid) {
        let (slot, epoch) = (self.base.slot, self.epoch);
        let retry = self.serve(client).await;
        let _ = self.messages.send(HoleMsg::Ended { slot, epoch, retry });
    }

    /// Возвращает `true`, если дыру не удалось завести по нашей вине (нет порта).
    async fn serve(&mut self, client: Uuid) -> bool {
        let (slot, label) = (self.base.slot, self.base.label.clone());
        self.base.phase(SlotPhase::Rendezvous);
        // Порт остаётся в банке, пока жива дыра: вернётся, когда задача закончится.
        let (port_lease, socket) = match lease_and_bind(&self.ports).await {
            Ok((lease, socket)) => (lease, Arc::new(socket)),
            Err(e) => {
                log::warn!("{label}дыра {slot}: не удалось занять порт: {e:#}");
                return true;
            }
        };
        let port = port_lease.port();
        let my_session = Uuid::new_v4();
        let endpoint = match &self.relay {
            None => SocketAddr::new(self.public_ip, port),
            Some((relays, name)) => match relays.open(name, port).await {
                Some((endpoint, back)) => {
                    // Первым по паре «релей — наш порт» пишем мы: на пути может стоять фильтр,
                    // пропускающий только поток, начатый сервером. Делаем это до ответа клиенту —
                    // раньше релею нечего пересылать.
                    if let Some(back) = back {
                        for _ in 0..PRIME_PACKETS {
                            let _ = socket.send_to(&Uuid::new_v4().into_bytes(), back).await;
                        }
                    }
                    log::info!("{label}дыра {slot}: через релей {name}, клиенту — {endpoint}");
                    self.base.via = Some(Arc::from(name.as_str()));
                    endpoint
                }
                None => {
                    log::warn!("{label}дыра {slot}: релей {name} не завёл сессию, закрываем");
                    return false;
                }
            },
        };
        let record = self.pair.record(slot, my_session, endpoint, 0);
        let _ = self.messages.send(HoleMsg::Offer { slot, epoch: self.epoch, record });
        log::info!("{label}дыра {slot}: ждём клиента на порту {port}");
        self.base.phase(SlotPhase::Punching);
        let attempt = punch::establish(
            socket.clone(),
            port,
            Vec::new(), // пассивно: отвечаем туда, откуда придёт клиент
            self.pair.identity(slot, my_session, client),
            PunchConfig::default(),
            self.base.events.clone(),
        );
        let link = tokio::select! {
            result = tokio::time::timeout(PUNCH_WINDOW, attempt) => match result {
                Ok(Ok(link)) => link,
                Ok(Err(e)) => {
                    log::warn!("{label}дыра {slot}: приём не удался: {e}");
                    return false;
                }
                Err(_) => {
                    log::info!("{label}дыра {slot}: клиент не пришёл за {PUNCH_WINDOW:?}, закрываем");
                    return false;
                }
            },
            _ = self.base.cmd_rx.recv() => return false,
        };
        let heard = report_heard(link.last_seen(), self.messages.clone());
        self.base.hold(link, heard).await;
        drop(port_lease);
        false
    }
}

// ---------------------------------------------------------------------------------------------
// Клиент
// ---------------------------------------------------------------------------------------------

/// Настройки клиента.
pub(crate) struct ClientConfig {
    pub server: IpAddr,
    /// Порты знакомства сервера: каждый запрос — на случайный из них.
    pub knock_ports: RangeInclusive<u16>,
    pub pair: Pair,
    pub bind_ip: IpAddr,
    pub bind_ifindex: Option<u32>,
    pub pool: PoolPolicy,
    pub hole_age: (Duration, Duration),
    /// Релей, разрешённый сервером (`RelayOffer`).
    pub relay: watch::Receiver<Option<crate::multilink::RelayGrant>>,
    /// Знакомство каждой дыры — со своего нового порта.
    pub fresh_knock_port: bool,
}

/// Сокет знакомства клиента: запросы серверу и разбор ответов по дырам.
struct ClientBootstrap {
    socket: UdpSocket,
    server: IpAddr,
    knock_ports: RangeInclusive<u16>,
    send: SendKeys,
    name: String,
    pair: Pair,
    recv: Mutex<RecvKeys>,
    offers: Offers,
    /// Свой сокет знакомства на каждую дыру (каналы «сервер — релей») вместо общего.
    fresh_knock_port: bool,
    bind_ip: IpAddr,
    bind_ifindex: Option<u32>,
}

impl ClientBootstrap {
    /// Шлёт запрос на порт знакомства релея `relay`, а без него — на случайный порт знакомства
    /// сервера, раз в `ASK_INTERVAL`, пока хэндл жив.
    fn ask(self: &Arc<Self>, record: Rendezvous, relay: Option<SocketAddr>) -> AbortOnDrop {
        let this = self.clone();
        AbortOnDrop(tokio::spawn(async move {
            let own = match this.fresh_knock_port {
                true => match crate::bind::udp(this.bind_ip, 0, this.bind_ifindex).await {
                    Ok(socket) => Some(socket),
                    Err(e) => {
                        log::warn!("сокет знакомства: {e}");
                        return;
                    }
                },
                false => None,
            };
            let mut ticker = tokio::time::interval(ASK_INTERVAL);
            let mut buf = [0u8; 1500];
            loop {
                // На свой сокет ответ ждём здесь же; общий читает `receive_offers`.
                tokio::select! {
                    _ = ticker.tick() => {}
                    Ok((n, _)) = async { own.as_ref().expect("проверено").recv_from(&mut buf).await }, if own.is_some() => {
                        this.accept_offer(&buf[..n]);
                        continue;
                    }
                }
                // Каждый раз заново: у каждого пакета свой счётчик в подписи.
                let mut packet = this.name.clone().into_bytes();
                packet.extend_from_slice(&codec::encode(&wrap(record.clone()), &this.send));
                let to = relay.unwrap_or_else(|| SocketAddr::new(this.server, random_port(&this.knock_ports)));
                let _ = own.as_ref().unwrap_or(&this.socket).send_to(&packet, to).await;
            }
        }))
    }

    /// Раскладывает ответ сервера по дырам (ответ на уже закрытую дыру отбрасывается).
    fn accept_offer(&self, packet: &[u8]) {
        let Some(offer) = unwrap(packet, &mut self.recv.lock().unwrap(), &self.pair) else { return };
        let Some(tx) = self.offers.lock().unwrap().get(&offer.slot).cloned() else { return };
        tx.send_if_modified(|current| {
            let changed = current.as_ref() != Some(&offer);
            if changed {
                log::debug!("знакомство: дыра {}, сервер предлагает {} (сессия {})", offer.slot, offer.addr, offer.session_id);
                *current = Some(offer.clone());
            }
            changed
        });
    }
}

/// Ответы сервера по номерам дыр: последний ответ дыры — в её `watch`.
type Offers = Arc<Mutex<HashMap<SlotId, watch::Sender<Option<PeerSession>>>>>;

/// Принимает ответы сервера на общий сокет знакомства.
async fn receive_offers(boot: Arc<ClientBootstrap>) {
    let mut buf = [0u8; 1500];
    loop {
        let Ok((n, _)) = boot.socket.recv_from(&mut buf).await else { continue };
        boot.accept_offer(&buf[..n]);
    }
}

/// Сокет знакомства и менеджер набора дыр клиента.
pub(crate) async fn start_client(label: &crate::label::Label, config: ClientConfig, factory: HoleFactory) -> Result<Vec<AbortOnDrop>> {
    let socket = crate::bind::udp(config.bind_ip, 0, config.bind_ifindex).await.context("сокет знакомства")?;
    let (send, recv) = config.pair.secret.bootstrap_keys();
    let name = peer_name(&config.pair.my_peer_id);
    let (server, knock_ports) = (config.server, config.knock_ports);
    log::info!("{label}VPS-клиент: сервер {server}, порты знакомства {}-{}", knock_ports.start(), knock_ports.end());
    let offers = Offers::default();
    let boot = Arc::new(ClientBootstrap {
        socket,
        server,
        knock_ports,
        send,
        name,
        pair: config.pair.clone(),
        recv: Mutex::new(recv),
        offers: offers.clone(),
        fresh_knock_port: config.fresh_knock_port,
        bind_ip: config.bind_ip,
        bind_ifindex: config.bind_ifindex,
    });
    let (ended_tx, ended_rx) = mpsc::unbounded_channel();
    let manager = Manager {
        boot: boot.clone(),
        pair: config.pair.clone(),
        bind_ip: config.bind_ip,
        bind_ifindex: config.bind_ifindex,
        factory,
        offers: offers.clone(),
        pool: config.pool,
        hole_age: config.hole_age,
        relay: config.relay,
        next_relay: 0,
        direct_fails: 0,
        opens: 0,
        blacklist: paths::Blacklist::default(),
        last_check: Instant::now(),
        holes: HashMap::new(),
        // Номера монотонные и не переиспользуются; старт случайный (до миллиона — чтобы в статусе
        // номера были короткими), чтобы перезапущенный клиент не пересёкся с номерами прошлого запуска.
        next_id: u32::from_le_bytes(Uuid::new_v4().into_bytes()[..4].try_into().expect("4 байта")) % 1_000_000,
        last_open: Instant::now() - config.pool.add_interval,
        ended_tx,
        started_ms: SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_millis() as u64).max(1),
    };
    Ok(vec![
        AbortOnDrop(tokio::spawn(receive_offers(boot))),
        AbortOnDrop(tokio::spawn(manager.run(ended_rx))),
    ])
}

/// Дыра, которую ведёт менеджер.
struct HoleRec {
    opened: Instant,
    max_age: Duration,
    via_relay: bool,
    _task: AbortOnDrop,
}

/// Менеджер набора дыр клиента: раз в секунду оценивает набор (`holes::plan`) и открывает новые
/// дыры или сливает старые и плохие. Номера назначает он.
struct Manager {
    boot: Arc<ClientBootstrap>,
    pair: Pair,
    bind_ip: IpAddr,
    bind_ifindex: Option<u32>,
    factory: HoleFactory,
    offers: Offers,
    pool: PoolPolicy,
    hole_age: (Duration, Duration),
    /// Релеи, разрешённые сервером: пока разрешение действует, часть новых дыр — через них.
    relay: watch::Receiver<Option<crate::multilink::RelayGrant>>,
    /// Какой релей из списка следующий (по кругу).
    next_relay: usize,
    /// Подряд не открывшихся прямых дыр (сбрасывается, когда живёт прямая дыра, прошедшая `OPEN_TIMEOUT`).
    direct_fails: u32,
    /// Сколько дыр открыто (для пробных прямых дыр при недоступном прямом пути).
    opens: u32,
    /// Пути (напрямую, через релей) с потерями вдвое выше лучшего: новых дыр на них не открываем.
    blacklist: paths::Blacklist,
    last_check: Instant,
    holes: HashMap<SlotId, HoleRec>,
    next_id: SlotId,
    last_open: Instant,
    ended_tx: mpsc::UnboundedSender<SlotId>,
    /// Время запуска процесса (мс Unix), во всех запросах знакомства: так сервер узнаёт о перезапуске.
    started_ms: u64,
}

impl Manager {
    async fn run(mut self, mut ended: mpsc::UnboundedReceiver<SlotId>) {
        let mut ticker = tokio::time::interval(MANAGE_INTERVAL);
        loop {
            tokio::select! {
                _ = ticker.tick() => self.evaluate(),
                Some(slot) = ended.recv() => {
                    if let Some(rec) = self.holes.remove(&slot) {
                        self.note_end(&rec);
                    }
                    // Не ждём очередного тика: замена нужна сразу, если дыр не хватает.
                    self.evaluate();
                }
            }
        }
    }

    /// Дыра закончилась: прямая, прожившая меньше `OPEN_TIMEOUT`, — не открылась (старые дыры
    /// сливаются по возрасту/потерям и живут минуты).
    fn note_end(&mut self, rec: &HoleRec) {
        if rec.via_relay || rec.opened.elapsed() >= OPEN_TIMEOUT + Duration::from_secs(2) {
            return;
        }
        self.direct_fails = self.direct_fails.saturating_add(1);
        if self.direct_fails == DIRECT_FAIL_LIMIT {
            log::info!(
                "{}прямой путь не открывается {} раз подряд — новые дыры через релей, каждая {}-я пробная напрямую",
                self.factory.label,
                DIRECT_FAIL_LIMIT,
                DIRECT_PROBE_EVERY
            );
        }
    }

    fn evaluate(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_check) >= paths::CHECK {
            self.last_check = now;
            self.check_paths(now);
        }
        let infos = {
            let registry = self.factory.registry.lock().unwrap();
            crate::holes::snapshot(&registry, self.holes.iter().map(|(&id, rec)| (id, rec.opened, rec.max_age)), now)
        };
        for action in plan(&infos, now.duration_since(self.last_open), &self.pool) {
            match action {
                Action::Open => {
                    if self.holes.len() < self.pool.max_total * 2 {
                        self.open(now);
                    }
                }
                Action::Retire(id) => {
                    log::debug!("{}политика набора: сливаем дыру {id}", self.factory.label);
                    send_command(&self.factory.ctl, id, HoleCmd::Retire);
                }
            }
        }
    }

    /// Раз в минуту: потери по путям (напрямую, через каждый релей); путь вдвое хуже лучшего — в
    /// чёрный список.
    fn check_paths(&mut self, now: Instant) {
        let label = &self.factory.label;
        for route in self.blacklist.expire(now) {
            log::info!("{label}путь {}: срок чёрного списка вышел, снова открываем дыры", paths::route_name(route));
        }
        let holes = self.factory.registry.lock().unwrap().holes();
        let losses = paths::path_losses(&holes);
        if losses.len() > 1 {
            let text: Vec<String> = losses.iter().map(|p| format!("{} {:.1}% ({} пак.)", paths::route_name(p.route), p.loss * 100.0, p.sample)).collect();
            log::info!("{label}потери по путям: {}", text.join("; "));
        }
        for (route, loss, best) in paths::judge(&losses) {
            if !self.blacklist.banned(route, now) {
                log::warn!(
                    "{label}путь {}: потери {:.1}% против лучших {:.1}% — в чёрный список, новых дыр на нём не открываем",
                    paths::route_name(route),
                    loss * 100.0,
                    best * 100.0
                );
            }
            self.blacklist.ban(route, now);
        }
    }

    fn open(&mut self, now: Instant) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.last_open = now;
        let max_age = jittered(self.hole_age.0, self.hole_age.1);
        let relayed = self.holes.values().filter(|h| h.via_relay).count();
        let (relays, share) = {
            let grant = self.relay.borrow();
            match grant.as_ref().filter(|g| g.valid(now)) {
                Some(g) => (g.relays.clone(), g.share),
                None => (Vec::new(), 0),
            }
        };
        // Чёрный список: сервер напрямую плохой — все новые дыры через релеи; релей плохой — мимо
        // него; плохо всё — список не действует.
        let (direct_ok, relays_ok) = self.blacklist.allowed(&relays, now);
        // Прямая дыра, прожившая дольше `OPEN_TIMEOUT`, открылась: прямой путь жив.
        if self.holes.values().any(|h| !h.via_relay && now.duration_since(h.opened) > OPEN_TIMEOUT + Duration::from_secs(2)) {
            if self.direct_fails >= DIRECT_FAIL_LIMIT {
                log::info!("{}прямой путь снова открывает дыры", self.factory.label);
            }
            self.direct_fails = 0;
        }
        self.opens = self.opens.wrapping_add(1);
        let direct_failing = self.direct_fails >= DIRECT_FAIL_LIMIT;
        let probe = direct_failing && self.opens % DIRECT_PROBE_EVERY == 0;
        let by_share = relay_wanted(share, relayed, self.holes.len());
        let relay = if relays_ok.is_empty() {
            None
        } else if !direct_ok || (direct_failing && !probe) || by_share {
            Some(relays_ok[self.next_relay % relays_ok.len()])
        } else {
            None
        };
        log::debug!(
            "{}дыра {id}: путь {} (в наборе {} из них релейных {relayed}, доля {share}%, по доле релей {by_share}, релеев разрешено {} годных {}, прямой годен {direct_ok}, прямых неудач подряд {}, пробная {probe})",
            self.factory.label,
            relay.map_or_else(|| "напрямую".to_string(), |r| format!("релей {r}")),
            self.holes.len(),
            relays.len(),
            relays_ok.len(),
            self.direct_fails,
        );
        if relay.is_some() {
            self.next_relay = self.next_relay.wrapping_add(1);
        }
        let (offer_tx, offer_rx) = watch::channel(None);
        self.offers.lock().unwrap().insert(id, offer_tx);
        let hole = ClientHole {
            boot: self.boot.clone(),
            pair: self.pair.clone(),
            bind_ip: self.bind_ip,
            bind_ifindex: self.bind_ifindex,
            offer_rx,
            base: self.factory.make(id, true, false),
            offers: self.offers.clone(),
            ended: self.ended_tx.clone(),
            started_ms: self.started_ms,
            relay,
        };
        let task = AbortOnDrop(tokio::spawn(hole.run()));
        self.holes.insert(id, HoleRec { opened: now, max_age, via_relay: relay.is_some(), _task: task });
    }
}

/// Рабочая задача одной дыры клиента (один проход, потом дыра не возвращается).
struct ClientHole {
    boot: Arc<ClientBootstrap>,
    pair: Pair,
    bind_ip: IpAddr,
    bind_ifindex: Option<u32>,
    offer_rx: watch::Receiver<Option<PeerSession>>,
    base: SlotBase,
    offers: Offers,
    ended: mpsc::UnboundedSender<SlotId>,
    started_ms: u64,
    /// Дыра идёт через релей: его порт знакомства (иначе — напрямую на сервер).
    relay: Option<SocketAddr>,
}

impl ClientHole {
    async fn run(mut self) {
        let slot = self.base.slot;
        self.serve().await;
        self.offers.lock().unwrap().remove(&slot);
        let _ = self.ended.send(slot);
    }

    async fn serve(&mut self) {
        let (slot, label) = (self.base.slot, self.base.label.clone());
        self.base.via = self.relay.map(|relay| Arc::from(relay.to_string()));
        // Asking: свой сокет (новый локальный адрес на каждую дыру) и сессия; спрашиваем, пока не
        // залинкуемся.
        self.base.phase(SlotPhase::Rendezvous);
        let socket = match crate::bind::udp(self.bind_ip, 0, self.bind_ifindex).await {
            Ok(socket) => Arc::new(socket),
            Err(e) => {
                log::warn!("{label}дыра {slot}: сокет дыры: {e}");
                return;
            }
        };
        let port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
        let my_session = Uuid::new_v4();
        let asking = self.boot.ask(
            self.pair.record(slot, my_session, SocketAddr::from(([0, 0, 0, 0], port)), self.started_ms),
            self.relay,
        );
        let deadline = tokio::time::sleep(OPEN_TIMEOUT);
        tokio::pin!(deadline);

        // Connecting: идём на порт из последнего ответа; ответ сменился — на новый.
        let link = 'connect: loop {
            let offer = tokio::select! {
                offer = self.offer_rx.wait_for(Option::is_some) => match offer {
                    Ok(offer) => offer.clone().expect("проверено"),
                    Err(_) => return,
                },
                _ = self.base.cmd_rx.recv() => return,
                _ = &mut deadline => {
                    log::info!("{label}дыра {slot}: сервер не ответил за {OPEN_TIMEOUT:?}, закрываем");
                    return;
                }
            };
            self.offer_rx.mark_unchanged();
            let target = offer.addr;
            match self.relay {
                Some(relay) => log::info!("{label}дыра {slot}: идём на порт релея {target} (знакомство через {relay})"),
                None => log::info!("{label}дыра {slot}: идём на порт сервера {target}"),
            }
            self.base.phase(SlotPhase::Punching);
            // Сокет говорит только с этим портом сервера (или релея): ядру не искать маршрут на
            // каждый пакет, чужие адреса отсекаются в ядре.
            if let Err(e) = socket.connect(target).await {
                log::warn!("{label}дыра {slot}: connect к {target}: {e}");
            }
            let attempt = punch::establish(
                socket.clone(),
                port,
                vec![target],
                self.pair.identity(slot, my_session, offer.session_id),
                PunchConfig { margin: 0, ..PunchConfig::default() },
                self.base.events.clone(),
            );
            tokio::select! {
                result = attempt => match result {
                    Ok(link) => break 'connect link,
                    Err(e) => {
                        log::warn!("{label}дыра {slot}: подключение не удалось: {e}");
                        return;
                    }
                },
                changed = self.offer_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue 'connect;
                }
                _ = self.base.cmd_rx.recv() => return,
                _ = &mut deadline => {
                    log::info!("{label}дыра {slot}: дыра не открылась за {OPEN_TIMEOUT:?}, закрываем");
                    return;
                }
            }
        };
        drop(asking);
        self.base.hold(link, std::future::pending()).await;
    }
}

mod paths;
pub mod relay;

#[cfg(test)]
mod integration;

#[cfg(test)]
mod tests {
    #[test]
    fn knock_port_is_random_and_stays_in_range() {
        let ports = 40500..=40599u16;
        let seen: std::collections::HashSet<u16> = (0..5000).map(|_| super::random_port(&ports)).collect();
        assert!(seen.iter().all(|p| ports.contains(p)), "порт вне диапазона");
        assert_eq!(seen.len(), 100, "за 5000 запросов должны выпасть все порты");
        assert_eq!(super::random_port(&(7..=7)), 7);
    }

    use super::*;

    #[test]
    fn relay_share_alternates_holes() {
        // Набор растёт с нуля: через релей через раз.
        let (mut relayed, mut picks) = (0, Vec::new());
        for total in 0..6 {
            let pick = relay_wanted(50, relayed, total);
            relayed += usize::from(pick);
            picks.push(pick);
        }
        assert_eq!(picks, [true, false, true, false, true, false]);
        assert!((0..10).all(|n| relay_wanted(100, n, n)));
        assert!(!relay_wanted(0, 0, 0));
    }

    #[test]
    fn server_address_with_or_without_port() {
        assert_eq!(parse_server("203.0.113.10"), Some("203.0.113.10:40000".parse().unwrap()));
        assert_eq!(parse_server("203.0.113.10:41000"), Some("203.0.113.10:41000".parse().unwrap()));
        assert_eq!(parse_server("vps"), None);
    }

    fn pair(me: Uuid, peer: Uuid) -> Pair {
        Pair { my_peer_id: me, peer_id: peer, secret: PairSecret::new(me, peer) }
    }

    #[test]
    fn only_signed_records_of_the_expected_peer_are_accepted() {
        let (me, peer) = (Uuid::new_v4(), Uuid::new_v4());
        let mine = pair(me, peer);
        let theirs = pair(peer, me);
        let (send, mut recv) = theirs.secret.bootstrap_keys();
        let endpoint = SocketAddr::from(([203, 0, 113, 10], 41234));
        let packet = |p: &Pair, slot: crate::multilink::SlotId| codec::encode(&wrap(p.record(slot, Uuid::new_v4(), endpoint, 0)), &send);

        let ok = unwrap(&packet(&theirs, 3), &mut recv, &mine).expect("запись пира");
        assert_eq!((ok.slot, ok.addr), (3, endpoint));
        let big = unwrap(&packet(&theirs, 4_000_000_000), &mut recv, &mine).expect("номера динамических дыр велики");
        assert_eq!(big.slot, 4_000_000_000);
        assert!(unwrap(&packet(&mine, 0), &mut recv, &mine).is_none(), "своя запись (эхо)");

        let stranger = pair(peer, Uuid::new_v4());
        assert!(unwrap(&packet(&stranger, 0), &mut recv, &mine).is_none(), "запись подписана чужим");
        let (foreign_send, _) = stranger.secret.bootstrap_keys();
        let foreign = codec::encode(&wrap(theirs.record(0, Uuid::new_v4(), endpoint, 0)), &foreign_send);
        assert!(unwrap(&foreign, &mut recv, &mine).is_none(), "пакет чужих ключей знакомства");
    }

    #[tokio::test]
    async fn listener_passes_only_the_expected_name() {
        let server = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).await.unwrap());
        let addr = server.local_addr().unwrap();
        let (commands_tx, commands_rx) = mpsc::channel(8);
        tokio::spawn(listen(vec![server], commands_rx));
        let (knocks_tx, mut knocks) = mpsc::channel(8);
        commands_tx.send(Command::Register { name: "0a1b2c3d".into(), token: Uuid::new_v4(), knocks: knocks_tx }).await.unwrap();
        let client = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        client.send_to(b"ffffffffpayload", addr).await.unwrap();
        client.send_to(b"0a1b2c3dpayload", addr).await.unwrap();
        let knock = tokio::time::timeout(Duration::from_secs(1), knocks.recv()).await.unwrap().unwrap();
        assert_eq!(knock.packet, b"payload");
        assert!(knocks.try_recv().is_err(), "чужое имя должно отбрасываться молча");
    }

    /// Прошлая версия клиента держит фиксированные слоты 0..9 и после потери дыры перерегистрирует
    /// тот же номер с новой сессией: сервер обязан завести дыру заново, а не молчать.
    #[tokio::test]
    async fn server_follows_a_legacy_client_that_reregisters_the_same_slot() {
        use crate::discovery::Discovery;
        use crate::multilink::{MultiLink, MultiLinkOptions};
        let (server_id, client_id) = (Uuid::new_v4(), Uuid::new_v4());
        let boot_port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let bootstrap = Bootstrap::bind(boot_port, 48200..=48299).await.unwrap();
        let (_server, _rx) = MultiLink::start_discovery(
            "",
            Discovery::VpsServer { public_ip: "127.0.0.1".parse().unwrap(), bootstrap },
            server_id,
            client_id,
            MultiLinkOptions::default(),
        )
        .await
        .unwrap();

        let client = pair(client_id, server_id);
        let (send, mut recv) = client.secret.bootstrap_keys();
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let server_addr = SocketAddr::from(([127, 0, 0, 1], boot_port));
        let mut ask = async |slot: SlotId, session: Uuid| -> PeerSession {
            for _ in 0..20 {
                let record = client.record(slot, session, SocketAddr::from(([127, 0, 0, 1], 50000)), 0);
                let mut packet = peer_name(&client_id).into_bytes();
                packet.extend_from_slice(&codec::encode(&wrap(record), &send));
                socket.send_to(&packet, server_addr).await.unwrap();
                let mut buf = [0u8; 1500];
                if let Ok(Ok((n, _))) = tokio::time::timeout(Duration::from_millis(200), socket.recv_from(&mut buf)).await
                    && let Some(offer) = unwrap(&buf[..n], &mut recv, &client)
                {
                    return offer;
                }
            }
            panic!("сервер не ответил на знакомство");
        };

        let first = ask(3, Uuid::new_v4()).await;
        assert_eq!(first.slot, 3);
        let second = ask(3, Uuid::new_v4()).await;
        assert_eq!(second.slot, 3);
        assert_ne!(first.session_id, second.session_id, "новая сессия клиента — новая дыра сервера");
        assert_ne!(first.addr, second.addr, "новая дыра занимает другой порт");
    }

    fn knock_core() -> KnockCore {
        KnockCore::new(4)
    }

    #[test]
    fn a_new_number_gets_a_hole_and_a_repeated_knock_finds_it() {
        let (mut core, session) = (knock_core(), Uuid::new_v4());
        assert!(matches!(core.knock(7, session, 100).action, KnockAction::Spawn { replace: false, .. }));
        assert_eq!(core.knock(7, session, 100).action, KnockAction::Existing, "повторный запрос раз в секунду дыры не множит");
    }

    #[test]
    fn the_same_number_with_a_new_session_replaces_the_hole_of_a_legacy_client() {
        let mut core = knock_core();
        let first = match core.knock(3, Uuid::new_v4(), 0).action {
            KnockAction::Spawn { epoch, .. } => epoch,
            other => panic!("{other:?}"),
        };
        let second = match core.knock(3, Uuid::new_v4(), 0).action {
            KnockAction::Spawn { epoch, replace: true } => epoch,
            other => panic!("{other:?}"),
        };
        assert_ne!(first, second);
        // Конец вытесненной дыры текущую не трогает.
        assert!(!core.on_ended(3, first, false));
        assert!(core.on_ended(3, second, false));
    }

    #[test]
    fn a_late_knock_of_a_closed_hole_does_not_revive_it_but_a_retry_does() {
        let (mut core, session) = (knock_core(), Uuid::new_v4());
        let KnockAction::Spawn { epoch, .. } = core.knock(9, session, 0).action else { panic!() };
        assert!(core.on_ended(9, epoch, false));
        assert_eq!(core.knock(9, session, 0).action, KnockAction::Ignore);
        // Не нашёлся порт — номер не закрыт, клиент попробует снова.
        let other = Uuid::new_v4();
        let KnockAction::Spawn { epoch, .. } = core.knock(10, other, 0).action else { panic!() };
        assert!(core.on_ended(10, epoch, true));
        assert!(matches!(core.knock(10, other, 0).action, KnockAction::Spawn { .. }));
    }

    #[test]
    fn a_restarted_client_closes_its_old_holes_and_old_knocks_are_ignored() {
        let mut core = knock_core();
        let old = Uuid::new_v4();
        core.knock(1, old, 1_000);
        core.knock(2, old, 1_000);
        let decision = core.knock(500, Uuid::new_v4(), 2_000);
        assert!(decision.restarted, "время запуска выросло — клиент перезапущен");
        assert!(matches!(decision.action, KnockAction::Spawn { .. }));
        assert_eq!(core.holes.len(), 1, "прошлые дыры закрыты");
        assert_eq!(
            core.knock(1, old, 1_000).action,
            KnockAction::Stale { started_ms: 1_000, known_ms: 2_000 },
            "запоздалый запрос прошлого экземпляра"
        );
        // Прошлая версия клиента время запуска не шлёт (0) — на решение это не влияет.
        assert!(matches!(core.knock(5, Uuid::new_v4(), 0).action, KnockAction::Spawn { .. }));
        // Первый запрос вообще — не «перезапуск».
        assert!(!knock_core().knock(1, Uuid::new_v4(), 777).restarted);
    }

    #[test]
    fn a_silent_client_is_forgotten_and_may_start_with_an_earlier_clock() {
        let mut core = knock_core();
        core.knock(1, Uuid::new_v4(), 5_000);
        let now = core.heard_at;
        assert!(!core.reset_if_silent(now + CLIENT_SILENCE), "ровно предел — ещё не молчание");
        // Пакеты по дырам молчание прерывают.
        core.heard(now + Duration::from_secs(15));
        assert!(!core.reset_if_silent(now + Duration::from_secs(30)));
        assert!(core.reset_if_silent(now + Duration::from_secs(36)));
        assert!(core.holes.is_empty() && core.client_started == 0);
        assert!(!core.reset_if_silent(now + Duration::from_secs(60)), "забывать больше нечего");
        // Клиент вернулся с часами, отстающими от прошлого запуска, — его принимают.
        let decision = core.knock(1, Uuid::new_v4(), 1_000);
        assert!(!decision.restarted);
        assert!(matches!(decision.action, KnockAction::Spawn { .. }));
    }

    #[test]
    fn stale_knocks_do_not_keep_a_silent_client_alive() {
        let mut core = knock_core();
        core.knock(1, Uuid::new_v4(), 5_000);
        core.heard_at = Instant::now() - Duration::from_secs(25);
        assert!(matches!(core.knock(2, Uuid::new_v4(), 1_000).action, KnockAction::Stale { .. }));
        assert!(core.reset_if_silent(Instant::now()), "отброшенный запрос тишину не прерывает");
    }

    #[test]
    fn a_client_cannot_hold_more_holes_than_the_limit() {
        let mut core = knock_core();
        for slot in 0..4 {
            assert!(matches!(core.knock(slot, Uuid::new_v4(), 0).action, KnockAction::Spawn { .. }));
        }
        assert_eq!(core.knock(4, Uuid::new_v4(), 0).action, KnockAction::Ignore, "предел дыр на клиента");
        // Существующим и перерегистрации номеру предел не мешает.
        let session = Uuid::new_v4();
        let KnockAction::Spawn { epoch, .. } = core.knock(2, session, 0).action else { panic!() };
        assert!(core.on_ended(2, epoch, false));
        assert!(matches!(core.knock(4, Uuid::new_v4(), 0).action, KnockAction::Spawn { .. }), "место освободилось");
    }
}
