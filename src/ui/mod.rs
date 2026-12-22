//! Local web UI: `tfwr-sim ui` (or the program with no arguments) serves a
//! single page on 127.0.0.1 where a script is pasted in and run on many seeds
//! of a leaderboard.
//!
//! The server uses only the standard library. It accepts requests only for its
//! own loopback host name and rejects cross-origin writes, so other web pages
//! cannot drive it.
use crate::cli::{self, AssetOptions, RunSettings};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tfwr_sim::{assets::Catalogue, run};

const PAGE: &str = include_str!("index.html");
const MAX_BODY: usize = 16 << 20;
/// How much of a seed's output the page gets.
const MAX_LINES: usize = 2000;
const MAX_OUTPUT: usize = 200_000;
/// Each seed stops after this much simulated time, so a script that never
/// reaches the goal cannot run forever. Every route takes well under it.
const TIME_LIMIT_NS: i64 = 4 * 3600 * 1_000_000_000;
/// Each seed also stops after about this many lines of output, which would
/// take up all memory.
const MOST_LINES: usize = 1_000_000;

struct Server {
    host: String,
    origin: String,
    catalogue: Arc<Catalogue>,
    /// Each leaderboard, and whether it needs the Mining DLC.
    leaderboards: Vec<(String, bool)>,
    runs: Mutex<HashMap<u64, Arc<Job>>>,
    next_id: AtomicU64,
}

struct Job {
    /// The script that runs.
    entry: String,
    total: u32,
    began: Instant,
    rows: Mutex<Vec<Row>>,
    stop: Arc<AtomicBool>,
    finished: Mutex<Option<f64>>,
}

pub(crate) fn command(args: &[String]) -> Result<ExitCode, String> {
    let mut assets = AssetOptions::default();
    let mut port = None;
    let mut open = true;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        if assets.assign(flag, &mut iter)? {
            continue;
        }
        match flag.as_str() {
            "--port" => {
                let value = cli::argument(flag, &mut iter)?;
                port = Some(
                    value
                        .parse::<u16>()
                        .map_err(|_| format!("invalid value for --port: {value}"))?,
                );
            }
            "--no-open" => open = false,
            _ => return Err(format!("unknown option {flag}. See --help.")),
        }
    }
    let bundle = assets.open()?;
    let catalogue = run::load_bundle(&bundle.data, &bundle.binding)?;
    let leaderboards = cli::catalogue_records(&bundle, "leaderboards")?
        .into_iter()
        .map(|(name, fields)| (name, fields["dlc"] == 1))
        .collect();
    // Without --port, a second copy that finds the usual port taken uses any
    // free one.
    let listener = match port {
        Some(port) => TcpListener::bind(("127.0.0.1", port))
            .map_err(|error| format!("cannot listen on 127.0.0.1:{port}: {error}"))?,
        None => TcpListener::bind(("127.0.0.1", 7341))
            .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
            .map_err(|error| format!("cannot listen on 127.0.0.1: {error}"))?,
    };
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let url = format!("http://127.0.0.1:{port}/");
    let server = Arc::new(Server {
        host: format!("127.0.0.1:{port}"),
        origin: format!("http://127.0.0.1:{port}"),
        catalogue,
        leaderboards,
        runs: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
    });
    println!("TFWR Simulator is open at {url}");
    println!("Close this window to stop it.");
    if open {
        open_browser(&url);
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let server = Arc::clone(&server);
        let connection = run::roomy_thread().spawn(move || {
            let _ = server.serve(stream);
        });
        connection.expect("a thread");
    }
    Ok(ExitCode::SUCCESS)
}

fn open_browser(url: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Response {
    status: u16,
    kind: &'static str,
    body: Vec<u8>,
}

impl Response {
    fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            kind: "application/json",
            body: serde_json::to_vec(value).unwrap_or_default(),
        }
    }

    fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, &json!({"error": message.into()}))
    }
}

impl Server {
    fn serve(&self, stream: TcpStream) -> std::io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let response = match read_request(&mut reader) {
            Ok(request) => self.route(&request),
            Err(error) => Response::error(400, error),
        };
        let mut stream = stream;
        let reason = match response.status {
            200 => "OK",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            _ => "Error",
        };
        write!(
            stream,
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
            response.status,
            response.kind,
            response.body.len()
        )?;
        stream.write_all(&response.body)?;
        stream.flush()
    }

    fn route(&self, request: &Request) -> Response {
        // Reject requests addressed to another host name (DNS rebinding) and
        // writes from other origins.
        let host = request.headers.get("host").map(String::as_str);
        if host != Some(self.host.as_str())
            && host != Some(&self.host.replace("127.0.0.1", "localhost"))
        {
            return Response::error(403, "unexpected Host header");
        }
        if request.method != "GET" {
            let origin = request.headers.get("origin").map(String::as_str);
            if origin.is_some_and(|origin| {
                origin != self.origin && origin != self.origin.replace("127.0.0.1", "localhost")
            }) {
                return Response::error(403, "cross-origin request refused");
            }
            if request
                .headers
                .get("content-type")
                .is_none_or(|kind| !kind.starts_with("application/json"))
            {
                return Response::error(400, "expected application/json");
            }
        }
        let parts: Vec<&str> = request.path.trim_matches('/').split('/').collect();
        let result = match (request.method.as_str(), parts.as_slice()) {
            ("GET", [""]) => {
                return Response {
                    status: 200,
                    kind: "text/html; charset=utf-8",
                    body: PAGE.as_bytes().to_vec(),
                };
            }
            ("GET", ["api", "info"]) => Ok(self.info()),
            ("POST", ["api", "runs"]) => self.start(&request.body),
            ("GET", ["api", "runs", id]) => self.poll(id, request.query.get("since")),
            ("POST", ["api", "runs", id, "stop"]) => self.job(id).map(|job| {
                job.stop.store(true, Ordering::Relaxed);
                json!({"stopping": true})
            }),
            (_, ["api", ..]) => return Response::error(404, "unknown endpoint"),
            _ => return Response::error(404, "not found"),
        };
        match result {
            Ok(value) => Response::json(200, &value),
            Err(error) => Response::error(400, error),
        }
    }

    fn info(&self) -> Value {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "leaderboards": self.leaderboards.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            "mining_leaderboards": self.leaderboards.iter().filter(|(_, dlc)| *dlc).map(|(name, _)| name).collect::<Vec<_>>(),
        })
    }

    fn job(&self, id: &str) -> Result<Arc<Job>, String> {
        let id: u64 = id.parse().map_err(|_| "invalid run id")?;
        self.runs
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| "unknown run".into())
    }

    /// Starts running the posted script on seeds 1 to `count` of a
    /// leaderboard, on every logical CPU.
    fn start(&self, body: &[u8]) -> Result<Value, String> {
        let options: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let entry = options["entry"].as_str().ok_or("missing script")?;
        let sources = options["files"]
            .as_array()
            .ok_or("missing script")?
            .iter()
            .map(|file| {
                let text = |key: &str| file[key].as_str().map(str::to_owned);
                Some((text("name")?, text("code")?))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or("invalid script")?;
        let (leaderboard, mining) = self
            .leaderboards
            .iter()
            .find(|(name, _)| options["leaderboard"] == name.as_str())
            .ok_or("choose a leaderboard")?;
        let count = u32::try_from(integer(&options["count"], 1)?)
            .ok()
            .filter(|count| (1..1 << 31).contains(count))
            .ok_or("the number of seeds must be positive")?;
        let seed = i32::try_from(integer(&options["seed"], 1)?)
            .map_err(|_| "starting seed must fit in a 32-bit integer")?;
        let repeatable = options["repeatable"].as_bool().unwrap_or(false);
        let entropy = if repeatable {
            run::EntropyMode::Repeatable
        } else {
            run::EntropyMode::Native
        };
        let request = cli::build_request(
            &RunSettings {
                leaderboard: Some(leaderboard.as_str()),
                simulation: None,
                seed,
                mining: *mining,
                maximum: None,
            },
            entry,
            sources,
        )?;
        let mut prepared =
            match run::Prepared::prepare_value(Arc::clone(&self.catalogue), &request)? {
                run::Preparation::Ready(prepared) => prepared,
                run::Preparation::ParseError(report) => {
                    return Ok(json!({"parse_error": describe(&report, entry)}));
                }
            };
        let stop = Arc::new(AtomicBool::new(false));
        prepared.set_patience(run::Patience {
            stop: Arc::clone(&stop),
            time_ns: TIME_LIMIT_NS,
            lines: MOST_LINES,
            reported: MAX_LINES + 1,
        });
        let workers = run::worker_count(usize::MAX, count);
        let job = Arc::new(Job {
            entry: entry.to_owned(),
            total: count,
            began: Instant::now(),
            rows: Mutex::new(vec![]),
            stop,
            finished: Mutex::new(None),
        });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut runs = self.runs.lock().unwrap();
            // Keep memory bounded: drop finished runs beyond the latest few.
            let mut finished: Vec<u64> = runs
                .iter()
                .filter(|(_, job)| job.finished.lock().unwrap().is_some())
                .map(|(id, _)| *id)
                .collect();
            finished.sort_unstable();
            for old in finished.iter().rev().skip(8) {
                runs.remove(old);
            }
            runs.insert(id, Arc::clone(&job));
        }
        let worker_job = Arc::clone(&job);
        let work = run::roomy_thread().spawn(move || {
            let job = worker_job;
            run::run_seeds(
                &prepared,
                prepared.seed(),
                count,
                workers,
                entropy,
                &job.stop,
                |ending| {
                    let stopped =
                        ending.status == "simulation_limit" && job.stop.load(Ordering::Relaxed);
                    (!stopped).then(|| {
                        // One seed's output is enough to see what a script prints.
                        let first = ending.seed == prepared.seed();
                        Row::new(ending, &job.entry, first)
                    })
                },
                |seed, row| {
                    let row = row.unwrap_or_else(|error| {
                        let row = json!({"status": "engine_error", "error": {"key": error}});
                        Some(Row {
                            seed,
                            ns: None,
                            reason: Some(describe(&row, &job.entry).into()),
                            output: None,
                        })
                    });
                    job.rows.lock().unwrap().extend(row);
                },
            );
            *job.finished.lock().unwrap() = Some(job.began.elapsed().as_secs_f64());
        });
        work.expect("a thread");
        Ok(json!({"id": id, "count": count}))
    }

    fn poll(&self, id: &str, since: Option<&String>) -> Result<Value, String> {
        let job = self.job(id)?;
        let since = since
            .and_then(|value| value.parse().ok())
            .unwrap_or(0_usize);
        let finished = *job.finished.lock().unwrap();
        let rows = job.rows.lock().unwrap();
        let fresh = rows.get(since.min(rows.len())..).unwrap_or_default();
        let fresh: Vec<_> = fresh.iter().map(Row::json).collect();
        Ok(json!({
            "finished": finished.is_some(),
            "done": rows.len(),
            "total": job.total,
            "wall_seconds": finished.unwrap_or_else(|| job.began.elapsed().as_secs_f64()),
            "rows": fresh,
        }))
    }
}

/// One seed's result as the page needs it.
struct Row {
    seed: i32,
    /// Its simulated time when it met the goal, otherwise why it failed.
    ns: Option<i64>,
    reason: Option<Box<str>>,
    output: Option<Box<str>>,
}
impl Row {
    fn new(ending: &run::Ending, entry: &str, output: bool) -> Self {
        let passed = ending.passed(true);
        Self {
            seed: ending.seed,
            ns: passed.then(|| ending.simulated_ns()),
            reason: (!passed).then(|| describe(&ending.report(), entry).into()),
            output: output.then(|| printed(ending.output()).into()),
        }
    }
    fn json(&self) -> Value {
        let mut row = json!({"seed": self.seed, "ns": self.ns, "reason": self.reason});
        if let Some(output) = &self.output {
            row["output"] = Value::from(&**output);
        }
        row
    }
}

/// What a seed printed, up to a limit.
fn printed(lines: &[Vec<u16>]) -> String {
    let mut text = String::new();
    for (index, line) in lines.iter().enumerate() {
        let line = String::from_utf16_lossy(line);
        if index == MAX_LINES || text.len() + line.len() > MAX_OUTPUT {
            text.push('…');
            break;
        }
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// Why a seed failed or the script did not parse, in words: an error key such
/// as `error_division_by_zero` becomes "Division by zero on line 3".
fn describe(row: &Value, entry: &str) -> String {
    let error = &row["error"];
    let Some(key) = error["key"].as_str() else {
        if row["status"] == "simulation_limit" {
            if row["simulated_ns"].as_i64() < Some(TIME_LIMIT_NS) {
                return "Printed over a million lines without reaching the goal".into();
            }
            return format!(
                "Did not reach the goal within {} hours",
                TIME_LIMIT_NS / 3_600_000_000_000
            );
        }
        let reason = cli::failure_reason(row);
        let mut letters = reason.chars();
        return letters.next().map_or(reason.clone(), |first| {
            first.to_uppercase().chain(letters).collect()
        });
    };
    let words = key.strip_prefix("error_").unwrap_or(key).replace('_', " ");
    let mut letters = words.chars();
    let text: String = letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default();
    let location = &error["location"];
    let line = location["position"]["line"]
        .as_u64()
        .or_else(|| location["line"].as_u64());
    match (location["module"].as_str(), line) {
        (Some(module), Some(line)) if module != entry => {
            format!("{text} ({module}.py, line {line})")
        }
        (_, Some(line)) => format!("{text} on line {line}"),
        _ => text,
    }
}

fn integer(value: &Value, default: i64) -> Result<i64, String> {
    match value {
        Value::Null => Ok(default),
        Value::String(text) if text.trim().is_empty() => Ok(default),
        Value::String(text) => text
            .trim()
            .parse()
            .map_err(|_| format!("expected an integer, got {text}")),
        other => other
            .as_i64()
            .ok_or_else(|| format!("expected an integer, got {other}")),
    }
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Result<Request, String> {
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or("empty request")?.to_owned();
    let target = parts.next().ok_or("missing request target")?.to_owned();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let (path, query) = (path.to_owned(), query.to_owned());
    let mut headers = HashMap::new();
    let mut header_bytes = 0;
    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        header_bytes += read;
        if read == 0 || header_bytes > 64 << 10 {
            return Err("malformed headers".into());
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .map_or(Ok(0), |value| value.parse())
        .map_err(|_| "invalid Content-Length")?;
    if length > MAX_BODY {
        return Err("request body too large".into());
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    let query = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name), decode(value))
        })
        .collect();
    Ok(Request {
        method,
        path: decode(&path),
        query,
        headers,
        body,
    })
}

fn decode(text: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        (byte as char).to_digit(16).map(|digit| digit as u8)
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let escaped = (byte == b'%')
            .then(|| Some(hex(*bytes.get(index + 1)?)? << 4 | hex(*bytes.get(index + 2)?)?))
            .flatten();
        match (byte, escaped) {
            (_, Some(decoded)) => {
                out.push(decoded);
                index += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (byte, _) => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::{MAX_LINES, decode, integer, printed};
    use serde_json::json;

    #[test]
    fn decodes_query_text() {
        assert_eq!(decode("C%3A%5CSaves%5CSave2"), "C:\\Saves\\Save2");
        assert_eq!(decode("a+b%"), "a b%");
        assert_eq!(decode("%zz"), "%zz");
        assert_eq!(decode("%E2%9C%93"), "\u{2713}");
    }

    #[test]
    fn shortens_long_output() {
        let lines = |lines: &[&str]| -> Vec<Vec<u16>> {
            lines
                .iter()
                .map(|line| line.encode_utf16().collect())
                .collect()
        };
        assert_eq!(printed(&lines(&["a", "b"])), "a\nb\n");
        assert_eq!(printed(&[]), "");
        let long = printed(&lines(&["a"; MAX_LINES + 1]));
        assert_eq!(long.lines().count(), MAX_LINES + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn reads_integers_from_form_values() {
        assert_eq!(integer(&json!("12"), 1).unwrap(), 12);
        assert_eq!(integer(&json!(""), 3).unwrap(), 3);
        assert_eq!(integer(&json!(null), 3).unwrap(), 3);
        assert!(integer(&json!("x"), 1).is_err());
    }
}
