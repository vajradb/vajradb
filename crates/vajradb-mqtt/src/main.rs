//! `vajradb-mqtt`: the MQTT connector. It subscribes to topics on a broker, reads plain
//! Unified Namespace topics (JSON payloads) and Sparkplug B topics (`spBv1.0/...`), and sends
//! the readings to a `vajradb-server` in batches. Readings of tags not in the server's catalog
//! are skipped and reported, never created.
//!
//! Nothing it has acknowledged is lost: each message's readings go to an on-disk buffer
//! (`vajradb_connect::Buffer`), synced, before the message is acknowledged to the broker (QoS
//! 1, manual acks), and its session is persistent, so the broker keeps what arrives while the
//! connector is down. A sender thread drains the buffer to the server. On SIGTERM or Ctrl-C it
//! stops reading, syncs and acknowledges what it accepted, and exits 0; the buffer keeps
//! whatever the server has not taken yet for the next start.
//!
//! Usage: see `USAGE`, and the user guide (docs/user/mqtt.md).

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rumqttc::{
    Client, Event, MqttOptions, Outgoing, Packet, Publish, QoS, RecvTimeoutError, SubscribeFilter,
    TlsConfiguration, Transport,
};
use vajradb_connect::{Buffer, Counts, Reading};
use vajradb_mqtt::sparkplug::Decoder;
use vajradb_mqtt::uns;

const USAGE: &str = "usage: vajradb-mqtt [--broker HOST:PORT] [--server URL] [--topic FILTER]... \
[--client-id ID] [--buffer DIR] [--buffer-mb MB] [--batch-size N] [--batch-ms MS] \
[--ca FILE [--cert FILE --key FILE]] [--username NAME [--password-file FILE]] \
[--server-ca FILE] [--token-file FILE] [--name NAME] [--health-ms MS]
  --broker      MQTT broker to subscribe to (default: 127.0.0.1:1883)
  --ca          connect to the broker over TLS, trusting the CA certificates in this PEM file
  --cert        client certificate (PEM) to present to the broker, with --key
  --key         the client certificate's private key (PEM)
  --username    user name to log in to the broker with
  --password-file  file holding the broker password (default: the VAJRADB_MQTT_PASSWORD
                variable)
  --server      VajraDB server to send to, http:// or https:// (default: http://127.0.0.1:8650)
  --server-ca   PEM file of the CA certificates to trust for an https:// server (default: the
                public CAs)
  --token-file  file holding the server's API token (default: the VAJRADB_TOKEN variable)
  --topic       topic filter to subscribe to, repeatable (default: #)
  --client-id   MQTT client id, which names the broker's session (default: vajradb-mqtt)
  --buffer      directory of the on-disk buffer, one per connector (default: vajradb-mqtt-buffer)
  --buffer-mb   largest the buffer grows while the server is unreachable (default: 1024)
  --batch-size  readings per request to the server (default: 1000)
  --batch-ms    longest a reading waits before it is sent, in milliseconds (default: 1000)
  --name        the connector's name in its health tags, _vajradb/connector/NAME/... (default:
                vajradb-mqtt@HOST)
  --health-ms   how often it writes its health tags, in milliseconds; 0 for never (default: 60000)";

/// The environment variables secrets are read from when no file is given.
const PASSWORD_VAR: &str = "VAJRADB_MQTT_PASSWORD";
const TOKEN_VAR: &str = "VAJRADB_TOKEN";

/// Messages accepted but not yet synced and acknowledged to the broker.
const PENDING: usize = 512;
/// How often the receiver checks for a stop while the broker is quiet.
const POLL: Duration = Duration::from_millis(100);
/// Longest a stop waits for the broker to take the acknowledgements and the disconnect.
const GOODBYE: Duration = Duration::from_secs(5);
/// The broker's name in the health tags: `_vajradb/connector/<name>/broker/connected`.
const BROKER: &str = "broker";
/// OPC UA's `BadCommunicationError`: the broker's connection failed.
const BAD_COMMUNICATION_ERROR: u32 = 0x8005_0000;

struct Config {
    host: String,
    port: u16,
    server: String,
    topics: Vec<String>,
    client_id: String,
    buffer: PathBuf,
    buffer_max: u64,
    batch_size: usize,
    batch_wait: Duration,
    /// TLS to the broker: its CA certificates, and the client certificate and key, if any.
    tls: Option<TlsConfiguration>,
    username: Option<String>,
    password_file: Option<PathBuf>,
    server_ca: Option<PathBuf>,
    token_file: Option<PathBuf>,
    name: String,
    health: Duration,
}

fn config() -> Result<Config, String> {
    let mut c = Config {
        host: "127.0.0.1".into(),
        port: 1883,
        server: "http://127.0.0.1:8650".into(),
        topics: vec![],
        client_id: "vajradb-mqtt".into(),
        buffer: "vajradb-mqtt-buffer".into(),
        buffer_max: 1024 << 20,
        batch_size: 1000,
        batch_wait: Duration::from_secs(1),
        tls: None,
        username: None,
        password_file: None,
        server_ca: None,
        token_file: None,
        name: vajradb_connect::default_name("vajradb-mqtt"),
        health: Duration::from_secs(60),
    };
    let (mut ca, mut cert, mut key) = (None, None, None);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |s: String| s.parse::<u64>().map_err(|e| format!("{arg}: {e}"));
        match arg.as_str() {
            "--broker" => {
                let b = value()?;
                let (host, port) = b.rsplit_once(':').ok_or("--broker: expected HOST:PORT")?;
                c.host = host.to_string();
                c.port = port.parse().map_err(|e| format!("--broker: {e}"))?;
            }
            "--server" => c.server = value()?,
            "--topic" => c.topics.push(value()?),
            "--client-id" => c.client_id = value()?,
            "--buffer" => c.buffer = value()?.into(),
            "--buffer-mb" => c.buffer_max = number(value()?)?.max(1) << 20,
            "--batch-size" => c.batch_size = number(value()?)?.max(1) as usize,
            "--batch-ms" => c.batch_wait = Duration::from_millis(number(value()?)?),
            "--ca" => ca = Some(value()?),
            "--cert" => cert = Some(value()?),
            "--key" => key = Some(value()?),
            "--username" => c.username = Some(value()?),
            "--password-file" => c.password_file = Some(value()?.into()),
            "--server-ca" => c.server_ca = Some(value()?.into()),
            "--token-file" => c.token_file = Some(value()?.into()),
            "--name" => c.name = value()?,
            "--health-ms" => c.health = Duration::from_millis(number(value()?)?),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {arg:?}\n{USAGE}")),
        }
    }
    vajradb_connect::check_name(&c.name).map_err(|e| format!("--name: {e}"))?;
    if c.topics.is_empty() {
        c.topics.push("#".into());
    }
    let read = |f: String| std::fs::read(&f).map_err(|e| format!("{f}: {e}"));
    let client_auth = match (cert, key) {
        (Some(cert), Some(key)) => Some((read(cert)?, read(key)?)),
        (None, None) => None,
        _ => return Err("--cert and --key go together".into()),
    };
    c.tls = match (ca, client_auth) {
        (Some(ca), client_auth) => Some(TlsConfiguration::Simple {
            ca: read(ca)?,
            alpn: None,
            client_auth,
        }),
        (None, None) => None,
        (None, Some(_)) => return Err("--cert needs --ca: a client certificate is for TLS".into()),
    };
    if c.password_file.is_some() && c.username.is_none() {
        return Err("--password-file needs --username".into());
    }
    Ok(c)
}

fn main() -> ExitCode {
    let c = match config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    // aws-lc-rs is the only provider built in; installing it also covers a build where a
    // dependency turns on another one, which would leave rustls without a default.
    install_provider();
    let secrets = (|| {
        let password = match &c.username {
            Some(_) => vajradb_connect::secret(PASSWORD_VAR, c.password_file.as_deref())?,
            None => None,
        };
        let token = vajradb_connect::secret(TOKEN_VAR, c.token_file.as_deref())?;
        let client = vajradb_connect::Client::secured(&c.server, token, c.server_ca.as_deref())?;
        io::Result::Ok((password, client))
    })();
    let (password, client) = match secrets {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let buffer = match Buffer::open(&c.buffer, c.buffer_max) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("opening the buffer {}: {e}", c.buffer.display());
            return ExitCode::FAILURE;
        }
    };
    if buffer.bytes() > 0 {
        eprintln!(
            "the buffer holds {} bytes from before: sending them first",
            buffer.bytes()
        );
    }
    let buffer = Mutex::new(buffer);
    let counts = Counts::default();
    counts.source(BROKER, vajradb_connect::BAD_NOT_CONNECTED);
    let stop = Arc::new(AtomicBool::new(false));
    stop_on_signal(stop.clone());
    let result = std::thread::scope(|s| {
        if !c.health.is_zero() {
            s.spawn(|| {
                let written = vajradb_connect::health(&buffer, &counts, &c.name, c.health, &stop);
                if let Err(e) = written {
                    eprintln!("buffer {}: {e}", c.buffer.display());
                    std::process::exit(1);
                }
            });
        }
        let sender = s.spawn(|| {
            let unreadable = "metrics or payloads unreadable";
            let (size, wait) = (c.batch_size, c.batch_wait);
            let sent =
                vajradb_connect::send(&buffer, client, size, wait, &counts, &stop, unreadable);
            if let Err(e) = sent {
                // Readings not synced were not acknowledged: the broker sends them again.
                eprintln!("buffer {}: {e}", c.buffer.display());
                std::process::exit(1);
            }
        });
        let result = receive(&c, password, &buffer, &counts, &stop);
        stop.store(true, Relaxed);
        sender.thread().unpark();
        result
    });
    match result {
        Ok(()) => {
            eprintln!("stopped; the buffer holds what the server has not taken");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("buffer {}: {e}", c.buffer.display());
            ExitCode::FAILURE
        }
    }
}

/// Makes aws-lc-rs rustls's crypto provider, for TLS to the broker (the server's client names
/// its provider itself).
fn install_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Sets `stop` on Ctrl-C, or SIGTERM (how systemd stops a service).
fn stop_on_signal(stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("signal runtime");
        rt.block_on(async {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{SignalKind, signal};
                let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
        });
        stop.store(true, Relaxed);
    });
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Subscribes and appends each message's readings to the buffer, acknowledging messages to the
/// broker once their readings are synced, until `stop`. Reconnects as needed. Returns an error
/// only if the buffer fails.
fn receive(
    c: &Config,
    password: Option<String>,
    buffer: &Mutex<Buffer>,
    counts: &Counts,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut options = MqttOptions::new(&c.client_id, &c.host, c.port);
    options.set_keep_alive(Duration::from_secs(30));
    options.set_max_packet_size(16 << 20, 64 << 10);
    // The broker keeps the subscriptions and the messages that arrive while we are down.
    options.set_clean_session(false);
    options.set_manual_acks(true);
    if let Some(tls) = &c.tls {
        options.set_transport(Transport::tls_with_config(tls.clone()));
    }
    if let Some(user) = &c.username {
        options.set_credentials(user, password.unwrap_or_default());
    }
    // Room for every pending ack: the requests are only read when the connection is polled.
    let (client, mut connection) = Client::new(options, 2 * PENDING);
    let mut sparkplug = Decoder::default();
    let mut pending: Vec<Publish> = vec![];
    let mut full = false;
    while !stop.load(Relaxed) {
        // Group commit: take every message ready now, then sync once and acknowledge them.
        let mut next = connection.recv_timeout(POLL).ok();
        while let Some(event) = next {
            match event {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    counts.source(BROKER, 0);
                    let filters = c
                        .topics
                        .iter()
                        .map(|t| SubscribeFilter::new(t.clone(), QoS::AtLeastOnce));
                    client.subscribe_many(filters).unwrap();
                }
                Ok(Event::Incoming(Packet::SubAck(_))) => {
                    println!("subscribed on {}:{}", c.host, c.port);
                }
                Ok(Event::Incoming(Packet::Publish(p))) => {
                    let readings = readings(&p, &mut sparkplug, counts);
                    if !readings.is_empty() {
                        let mut b = buffer.lock().unwrap();
                        vajradb_connect::append(&mut b, &readings, counts, &mut full)?;
                    }
                    pending.push(p);
                }
                Ok(_) => {}
                Err(e) => {
                    counts.source(BROKER, BAD_COMMUNICATION_ERROR);
                    eprintln!("broker {}:{}: {e}; reconnecting", c.host, c.port);
                    commit(&client, buffer, &mut pending)?;
                    std::thread::sleep(Duration::from_secs(1));
                    break;
                }
            }
            next = match pending.len() < PENDING {
                true => connection.try_recv().ok(),
                false => None,
            };
        }
        commit(&client, buffer, &mut pending)?;
    }
    // Everything accepted is synced and its ack queued: send the acks and say goodbye. What
    // arrives meanwhile is not acknowledged, so the broker keeps it for the next session.
    let _ = client.disconnect();
    let deadline = Instant::now() + GOODBYE;
    while Instant::now() < deadline {
        match connection.recv_timeout(POLL) {
            Ok(Ok(Event::Outgoing(Outgoing::Disconnect)))
            | Ok(Err(_))
            | Err(RecvTimeoutError::Disconnected) => break,
            _ => {}
        }
    }
    Ok(())
}

/// The readings in a message, counting what cannot be read.
fn readings(p: &Publish, sparkplug: &mut Decoder, counts: &Counts) -> Vec<Reading> {
    let now = now_ms();
    if Decoder::handles(&p.topic) {
        let d = sparkplug.decode(&p.topic, &p.payload, now);
        counts.unreadable.fetch_add(d.unreadable as u64, Relaxed);
        d.readings
    } else if let Some(r) = uns::reading(&p.topic, &p.payload, now) {
        vec![r]
    } else {
        counts.unreadable.fetch_add(1, Relaxed);
        vec![]
    }
}

/// Syncs the buffer, then acknowledges the pending messages to the broker.
fn commit(client: &Client, buffer: &Mutex<Buffer>, pending: &mut Vec<Publish>) -> io::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    buffer.lock().unwrap().sync()?;
    for p in pending.drain(..) {
        // Fails only once the connection is gone, and then the broker sends it again.
        let _ = client.ack(&p);
    }
    Ok(())
}
