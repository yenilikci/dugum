//! `dugum serve`: a page in the browser that queries the database.
//!
//! The server is only for this computer and for its own page, so it knows just enough HTTP
//! for that. Other pages in the same browser can reach it too. Two checks keep them out:
//! the `Host` has to be local, which stops names that are made to lead here, and a query
//! needs a header that no other page can send without being asked for permission.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use dugum::{Answer, Database, Limits, Node, Parameters, Relationship, Value};

/// How many rows the page gets. It says so if there are more.
const MOST_SHOWN: usize = 5_000;
/// How many rows a query can keep in memory.
const MOST_ROWS: usize = 2_000_000;
/// How many bytes these rows, or a single value, can take.
const MOST_MEMORY: usize = 512 << 20;
/// How many bytes the head and the body of a request can have.
const LONGEST_HEAD: u64 = 16 << 10;
const LONGEST_BODY: u64 = 16 << 20;
/// How long the browser can take to send a request or to read the answer.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long it takes at most to notice that a query has ended.
const GLANCE: Duration = Duration::from_millis(100);

const PAGE: &str = include_str!("serve/index.html");
const STYLE: &str = include_str!("serve/app.css");
const SCRIPT: &str = include_str!("serve/app.js");

/// Listens on this port, or on any free one if it is 0.
pub(crate) fn listen(port: u16) -> io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let address = listener.local_addr()?;
    Ok((listener, address))
}

/// Answers requests until the program is stopped.
pub(crate) fn serve(
    database: &Database,
    listener: &TcpListener,
    port: u16,
    page: &str,
    time: Duration,
) {
    let mut limits = Limits::default();
    limits.time = Some(time);
    limits.rows = Some(MOST_ROWS);
    limits.memory = Some(MOST_MEMORY);
    thread::scope(|scope| {
        for stream in listener.incoming().flatten() {
            // If one fails, the browser notices, and the next can still work.
            let _ = thread::Builder::new().spawn_scoped(scope, move || {
                let _ = answer(database, &stream, port, page, limits);
            });
        }
    });
}

/// The page with the name of the file in it.
pub(crate) fn page(name: &str, read_only: bool) -> String {
    let mut safe = String::new();
    for c in name.chars() {
        match c {
            '&' => safe.push_str("&amp;"),
            '<' => safe.push_str("&lt;"),
            '"' => safe.push_str("&quot;"),
            c => safe.push(c),
        }
    }
    let mode = if read_only {
        "<span class=\"mode\">Read only</span>"
    } else {
        ""
    };
    // The name last, as it can be anything.
    PAGE.replace("{mode}", mode).replace("{file}", &safe)
}

fn answer(
    database: &Database,
    stream: &TcpStream,
    port: u16,
    page: &str,
    limits: Limits,
) -> io::Result<()> {
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut input = BufReader::new(stream);
    let Some(request) = Request::read(&mut input)? else {
        return reply(stream, "400 Bad Request", "text/plain", "not a request");
    };
    if !request.is_local(port) {
        return reply(stream, "403 Forbidden", "text/plain", "not a local address");
    }
    let (kind, text) = match (&request.method[..], &request.path[..]) {
        ("GET", "/") => ("text/html", page),
        ("GET", "/app.css") => ("text/css", STYLE),
        ("GET", "/app.js") => ("text/javascript", SCRIPT),
        ("POST", "/query") if !request.is_from_page => {
            return reply(stream, "403 Forbidden", "text/plain", "not from the page");
        }
        ("POST", "/query") if request.length > LONGEST_BODY => {
            let status = "413 Content Too Large";
            return reply(stream, status, "text/plain", "the query is too long");
        }
        ("POST", "/query") => {
            let mut body = String::new();
            input.take(request.length).read_to_string(&mut body)?;
            let query = Query::watched(database, stream, limits)?;
            let json = query.run(&body);
            return reply(stream, "200 OK", "application/json", &json);
        }
        _ => {
            return reply(
                stream,
                "404 Not Found",
                "text/plain",
                "there is nothing here",
            );
        }
    };
    reply(stream, "200 OK", kind, text)
}

fn reply(mut stream: &TcpStream, status: &str, kind: &str, body: &str) -> io::Result<()> {
    // The page shows data from anywhere, so nothing but its own files may run in it.
    let head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {kind}; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; \
         connect-src 'self'; img-src 'self' data: blob:; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

/// What matters of the head of a request.
struct Request {
    method: String,
    path: String,
    host: String,
    is_from_page: bool,
    length: u64,
}

impl Request {
    /// `None` if it cannot be understood.
    fn read(input: &mut impl io::BufRead) -> io::Result<Option<Self>> {
        let mut head = input.take(LONGEST_HEAD).lines();
        let first = head.next().transpose()?.unwrap_or_default();
        let mut words = first.split(' ');
        let (Some(method), Some(path)) = (words.next(), words.next()) else {
            return Ok(None);
        };
        let mut request = Self {
            method: method.to_owned(),
            path: path.to_owned(),
            host: String::new(),
            is_from_page: false,
            length: 0,
        };
        for line in head {
            let line = line?;
            if line.is_empty() {
                return Ok(Some(request));
            }
            let Some((name, value)) = line.split_once(':') else {
                return Ok(None);
            };
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "host" => value.clone_into(&mut request.host),
                "x-dugum" => request.is_from_page = true,
                "content-length" => {
                    let Ok(length) = value.parse() else {
                        return Ok(None);
                    };
                    request.length = length;
                }
                _ => {}
            }
        }
        Ok(None)
    }

    fn is_local(&self, port: u16) -> bool {
        let name = match self.host.rsplit_once(':') {
            Some((name, digits)) if digits.parse() == Ok(port) => name,
            Some(_) => return false,
            None => &self.host,
        };
        matches!(name, "localhost" | "127.0.0.1")
    }
}

/// A query that stops when the page does not wait for it any more: after its button to stop,
/// or when somebody closes it.
struct Query<'d> {
    database: &'d Database,
    limits: Limits,
    /// True when there is nobody to answer.
    stop: Arc<AtomicBool>,
}

impl<'d> Query<'d> {
    fn watched(database: &'d Database, stream: &TcpStream, limits: Limits) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let query = Self {
            database,
            limits,
            stop: stop.clone(),
        };
        let stream = stream.try_clone()?;
        stream.set_read_timeout(Some(GLANCE))?;
        // It is not waited for, as an answer should not take that much longer.
        thread::Builder::new().spawn(move || {
            // The query has the only other one.
            while Arc::strong_count(&stop) > 1 {
                match stream.peek(&mut [0]) {
                    // Which of the two it is depends on the system.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) => {}
                    // The browser sends nothing more, so this is not for us.
                    Ok(1..) => return,
                    Ok(0) | Err(_) => return stop.store(true, Ordering::Relaxed),
                }
            }
        })?;
        Ok(query)
    }

    fn ask(&self, query: &str, parameters: &Parameters) -> Result<Answer, dugum::Error> {
        let Self {
            database, limits, ..
        } = self;
        database.run_until(&self.stop, *limits, query, parameters)
    }

    /// After the text of the query, each after a zero byte, can come the parameters as a map
    /// in openCypher and the ids of the nodes for `$nodes`.
    fn run(&self, body: &str) -> String {
        let mut parts = body.split('\0');
        let query = parts.next().unwrap_or_default();
        let start = Instant::now();
        let result = self.parameters(parts.next()).and_then(|mut parameters| {
            if let Some(ids) = parts.next() {
                parameters.insert("nodes".to_owned(), nodes(ids));
            }
            let answer = self.ask(query, &parameters);
            answer.map_err(|error| Failure::new(&error))
        });
        match result {
            Ok(answer) => show(&answer, start.elapsed()),
            Err(failure) => failure.show(),
        }
    }

    /// The database itself reads the map, so every value of openCypher can be in it.
    fn parameters(&self, text: Option<&str>) -> Result<Parameters, Failure> {
        let text = text.unwrap_or_default().trim();
        if text.is_empty() {
            return Ok(Parameters::new());
        }
        let answer = self.ask(&format!("RETURN {text} AS parameters"), &Parameters::new());
        match answer.map(|answer| answer.rows.into_iter().flatten().next()) {
            Ok(Some(Value::Map(map))) => Ok(map),
            Ok(_) => Err(Failure::of_parameters("they have to be a map")),
            Err(dugum::Error::Query(error)) => Err(Failure::of_parameters(&error.message)),
            Err(error) => Err(Failure::new(&error)),
        }
    }
}

fn nodes(ids: &str) -> Value {
    let node = |id| {
        let mut node = Node::default();
        node.id = id;
        Value::Node(Box::new(node))
    };
    let ids = ids.split(',').filter_map(|id| id.parse().ok());
    Value::List(ids.map(node).collect())
}

/// Why there is no answer.
struct Failure {
    message: String,
    code: &'static str,
    position: Option<(usize, usize)>,
}

impl Failure {
    fn new(error: &dugum::Error) -> Self {
        match error {
            dugum::Error::Query(error) => Self {
                message: error.message.clone(),
                code: error.code,
                position: error.position,
            },
            error => Self {
                message: error.to_string(),
                code: "",
                position: None,
            },
        }
    }

    fn of_parameters(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            code: "Parameters",
            position: None,
        }
    }

    fn show(&self) -> String {
        let mut json = String::from("{\"error\":");
        put_text(&mut json, &self.message);
        json.push_str(",\"code\":");
        put_text(&mut json, self.code);
        if let Some((line, column)) = self.position {
            let _ = write!(json, ",\"line\":{line},\"column\":{column}");
        }
        json.push('}');
        json
    }
}

/// The answer as JSON. Every number is a text, as JavaScript cannot hold all integers.
fn show(answer: &Answer, time: Duration) -> String {
    let mut found = Found::default();
    let mut json = String::from("{\"columns\":");
    put_all(&mut json, &answer.columns, |json, name| {
        put_text(json, name);
    });
    json.push_str(",\"rows\":");
    let shown = &answer.rows[..answer.rows.len().min(MOST_SHOWN)];
    put_all(&mut json, shown, |json, row| {
        put_all(json, row, |json, value| {
            found.look(value);
            put_value(json, value);
        });
    });
    json.push_str(",\"nodes\":");
    put_all(&mut json, &found.nodes, |json, node| {
        let _ = write!(json, "{{\"id\":\"{}\",\"labels\":", node.id);
        put_all(json, &node.labels, |json, label| put_text(json, label));
        json.push_str(",\"properties\":");
        put_properties(json, &node.properties);
        json.push('}');
    });
    json.push_str(",\"relationships\":");
    put_all(&mut json, &found.relationships, |json, relationship| {
        let Relationship { id, start, end, .. } = relationship;
        let _ = write!(
            json,
            "{{\"id\":\"{id}\",\"start\":\"{start}\",\"end\":\"{end}\",\"type\":"
        );
        put_text(json, &relationship.kind);
        json.push_str(",\"properties\":");
        put_properties(json, &relationship.properties);
        json.push('}');
    });
    let milliseconds = time.as_secs_f64() * 1000.0;
    let _ = write!(
        json,
        ",\"total\":{},\"time\":{milliseconds:.3}}}",
        answer.rows.len()
    );
    json
}

/// Every node and relationship of an answer once, for the graph.
#[derive(Default)]
struct Found<'a> {
    seen: BTreeSet<(bool, u64)>,
    nodes: Vec<&'a Node>,
    relationships: Vec<&'a Relationship>,
}

impl<'a> Found<'a> {
    fn look(&mut self, value: &'a Value) {
        match value {
            Value::Node(node) => self.add_node(node),
            Value::Relationship(relationship) => self.add_relationship(relationship),
            Value::Path(path) => {
                path.nodes.iter().for_each(|node| self.add_node(node));
                let relationships = path.relationships.iter();
                relationships.for_each(|relationship| self.add_relationship(relationship));
            }
            Value::List(items) => items.iter().for_each(|item| self.look(item)),
            Value::Map(map) => map.values().for_each(|item| self.look(item)),
            _ => {}
        }
    }

    fn add_node(&mut self, node: &'a Node) {
        if self.seen.insert((true, node.id)) {
            self.nodes.push(node);
        }
    }

    fn add_relationship(&mut self, relationship: &'a Relationship) {
        if self.seen.insert((false, relationship.id)) {
            self.relationships.push(relationship);
        }
    }
}

fn put_properties(json: &mut String, properties: &Parameters) {
    json.push('{');
    for (place, (name, value)) in properties.iter().enumerate() {
        if place > 0 {
            json.push(',');
        }
        put_text(json, name);
        json.push(':');
        put_value(json, value);
    }
    json.push('}');
}

/// A list with the kind of the value, its text, and the nodes and relationships in it.
fn put_value(json: &mut String, value: &Value) {
    let kind = match value {
        Value::Null => "null",
        Value::Boolean(_) => "boolean",
        Value::Integer(_) | Value::Float(_) => "number",
        Value::String(_) => "string",
        Value::Node(_) => "node",
        Value::Relationship(_) => "relationship",
        Value::Path(_) => "path",
        Value::List(_) => "list",
        Value::Map(_) => "map",
        _ => "time",
    };
    let _ = write!(json, "[\"{kind}\",");
    match value {
        Value::String(text) => put_text(json, text),
        value => put_text(json, &value.to_string()),
    }
    let mut found = Found::default();
    found.look(value);
    for node in found.nodes {
        let _ = write!(json, ",\"n{}\"", node.id);
    }
    for relationship in found.relationships {
        let _ = write!(json, ",\"r{}\"", relationship.id);
    }
    json.push(']');
}

fn put_all<'a, T>(json: &mut String, items: &'a [T], mut put: impl FnMut(&mut String, &'a T)) {
    json.push('[');
    for (place, item) in items.iter().enumerate() {
        if place > 0 {
            json.push(',');
        }
        put(json, item);
    }
    json.push(']');
}

fn put_text(json: &mut String, text: &str) {
    json.push('"');
    for c in text.chars() {
        match c {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(json, "\\u{:04x}", u32::from(c));
            }
            c => json.push(c),
        }
    }
    json.push('"');
}
