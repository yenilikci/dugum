//! `dugum serve` answers its own page and nobody else.
#![cfg(feature = "cli")]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::{env, fs, process};

struct Server {
    program: Child,
    address: String,
    file: PathBuf,
}

impl Server {
    /// The name of the file is shown in the page, so it has what could break out of it.
    fn start(name: &str) -> Self {
        let file = env::temp_dir().join(format!("{name}-{}.db", process::id()));
        let _ = fs::remove_file(&file);
        let mut program = Command::new(env!("CARGO_BIN_EXE_dugum"))
            .arg("serve")
            .arg(&file)
            .args(["--port", "0", "--timeout", "1"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let output = program.stdout.as_mut().unwrap();
        BufReader::new(output).read_line(&mut line).unwrap();
        let address = line.trim().rsplit_once("http://").unwrap().1.to_owned();
        Self {
            program,
            address,
            file,
        }
    }

    fn send(&self, first: &str, host: &str, more: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        write!(
            stream,
            "{first} HTTP/1.1\r\nHost: {host}\r\n{more}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    fn query(&self, body: &str) -> String {
        self.send("POST /query", &self.address, "X-Dugum: 1\r\n", body)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
        let _ = fs::remove_file(&self.file);
    }
}

#[test]
fn the_page_and_its_queries_are_answered() {
    let server = Server::start("dugum-serve-page");
    for (path, kind) in [
        ("/", "text/html"),
        ("/app.js", "text/javascript"),
        ("/app.css", "text/css"),
    ] {
        let answer = server.send(&format!("GET {path}"), &server.address, "", "");
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{path}");
        assert!(answer.contains(kind), "{path}");
        assert!(answer.contains("default-src 'none'"), "{path}");
    }

    let answer = server.query(
        "CREATE (a:Person {name: $name})-[r:KNOWS]->(b) RETURN a, r, 9007199254740993 AS n\0{name: '<b>\"Ada\"'}",
    );
    assert!(answer.contains(r#""columns":["a","r","n"]"#), "{answer}");
    assert!(answer.contains(r#"\"Ada\""#), "{answer}");
    // JavaScript would round this number, so it is text.
    assert!(answer.contains(r#""9007199254740993""#), "{answer}");

    let answer = server.query("MATCH (n) WHERE n IN $nodes RETURN count(n) AS n\0\x000,1");
    assert!(answer.contains(r#""2""#), "{answer}");

    let answer = server.query("MATCH (n) GIVE n");
    assert!(answer.contains(r#""line":1,"column":11"#), "{answer}");

    let answer =
        server.query("UNWIND range(1, 1000000) AS a UNWIND range(1, 1000000) AS b RETURN count(b)");
    assert!(answer.contains("TimeLimit"), "{answer}");
}

#[test]
fn others_are_refused() {
    let server = Server::start("dugum-serve-others");
    let port = server.address.rsplit_once(':').unwrap().1;
    let create = "CREATE (:Bad)";
    let ask = "X-Dugum: 1\r\n";
    for (first, host, more) in [
        // A name that is made to lead to this computer.
        ("POST /query", format!("evil.example:{port}"), ask),
        ("GET /", format!("evil.example:{port}"), ""),
        ("POST /query", "localhost:1".to_owned(), ask),
        // A form or a script of another page.
        ("POST /query", server.address.clone(), ""),
    ] {
        let answer = server.send(first, &host, more, create);
        assert!(answer.starts_with("HTTP/1.1 403"), "{first} {host}");
    }
    // Nothing permits another page to send the header.
    let answer = server.send("OPTIONS /query", &server.address, "", "");
    assert!(!answer.to_lowercase().contains("access-control"));
    let answer = server.query("MATCH (n) RETURN count(n) AS n");
    assert!(answer.contains(r#""0""#), "{answer}");
}

#[cfg(unix)]
#[test]
fn the_name_of_the_file_stays_text() {
    let server = Server::start("a\"<img src=x>&");
    let page = server.send("GET /", &server.address, "", "");
    assert!(page.contains("a&quot;&lt;img src=x>&amp;"));
    assert!(!page.contains("<img"));
}
