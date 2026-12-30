// Runs the `dugum` program, built for WASI, with one file that lives in memory.
const FILE = "knots.db";
let code, file, size;

const ready = Promise.all([WebAssembly.compileStreaming(fetch("dugum.wasm")), fetch(FILE).then((r) => r.arrayBuffer())])
  .then(([module, bytes]) => { code = module; file = new Uint8Array(bytes); size = bytes.byteLength; });

const OK = 0, BAD_FILE = 8, MISSING = 44, NOT_THERE = 52;

function run(args) {
  const said = { 1: [], 2: [] }, encoder = new TextEncoder(), words = ["dugum", ...args].map((a) => encoder.encode(a + "\0"));
  let memory, at = 0, exit = 0;
  const view = () => new DataView(memory.buffer), bytes = (from, length) => new Uint8Array(memory.buffer, from, length);
  const grow = (to) => {
    if (to > file.length) { const more = new Uint8Array(Math.max(to, file.length * 2)); more.set(file.subarray(0, size)); file = more; }
    if (to < size) file.fill(0, to, size);
    size = to;
  };
  // Goes over the buffers of a call, and counts what `each` says it moved.
  const buffers = (list, count, out, each) => {
    let sum = 0;
    for (let i = 0; i < count; i++) {
      const part = bytes(view().getUint32(list + i * 8, true), view().getUint32(list + i * 8 + 4, true)), moved = each(part, sum);
      sum += moved;
      if (moved < part.length) break;
    }
    view().setUint32(out, sum, true);
    return OK;
  };
  const read = (from) => (part, sum) => {
    const piece = file.subarray(Math.min(from + sum, size), Math.min(from + sum + part.length, size));
    part.set(piece);
    return piece.length;
  };
  const write = (to) => (part, sum) => { if (to + sum + part.length > size) grow(to + sum + part.length); file.set(part, to + sum); return part.length; };
  const stat = (out, folder) => {
    bytes(out, 64).fill(0);
    view().setUint8(out + 16, folder ? 3 : 4);
    view().setBigUint64(out + 24, 1n, true);
    view().setBigUint64(out + 32, BigInt(folder ? 0 : size), true);
    return OK;
  };
  const isFile = (from, length) => new TextDecoder().decode(bytes(from, length)).replace(/^\.?\//, "") === FILE;

  const calls = {
    args_sizes_get: (n, all) => { view().setUint32(n, words.length, true); view().setUint32(all, words.reduce((s, w) => s + w.length, 0), true); return OK; },
    args_get: (list, to) => { for (const word of words) { view().setUint32(list, to, true); bytes(to, word.length).set(word); list += 4; to += word.length; } return OK; },
    environ_sizes_get: (n, all) => { view().setUint32(n, 0, true); view().setUint32(all, 0, true); return OK; },
    environ_get: () => OK,
    random_get: (to, length) => { crypto.getRandomValues(bytes(to, length)); return OK; },
    clock_time_get: (kind, _, out) => {
      view().setBigUint64(out, BigInt(Math.round((kind === 0 ? performance.timeOrigin + performance.now() : performance.now()) * 1e6)), true);
      return OK;
    },
    fd_close: () => OK,
    fd_sync: () => OK,
    fd_fdstat_set_flags: () => OK,
    fd_fdstat_get: (fd, out) => { bytes(out, 24).fill(0); view().setUint8(out, fd < 3 ? 2 : fd === 3 ? 3 : 4); view().setBigUint64(out + 8, ~0n & 0xffffffffffffffffn, true); view().setBigUint64(out + 16, 0xffffffffffffffffn, true); return OK; },
    fd_filestat_get: (fd, out) => stat(out, fd === 3),
    fd_filestat_set_size: (_, to) => { grow(Number(to)); return OK; },
    fd_prestat_get: (fd, out) => { if (fd !== 3) return BAD_FILE; view().setUint32(out, 0, true); view().setUint32(out + 4, 1, true); return OK; },
    fd_prestat_dir_name: (_, to) => { bytes(to, 1)[0] = 46; return OK; },
    fd_pread: (_, list, count, from, out) => buffers(list, count, out, read(Number(from))),
    fd_pwrite: (_, list, count, to, out) => buffers(list, count, out, write(Number(to))),
    fd_read: (fd, list, count, out) => { if (fd < 3) return buffers(list, count, out, () => 0); const answer = buffers(list, count, out, read(at)); at += view().getUint32(out, true); return answer; },
    fd_write: (fd, list, count, out) => {
      if (fd < 3) return buffers(list, count, out, (part) => { said[fd].push(part.slice()); return part.length; });
      const answer = buffers(list, count, out, write(at));
      at += view().getUint32(out, true);
      return answer;
    },
    fd_seek: (fd, by, from, out) => { if (fd < 3) return NOT_THERE; at = Number(by) + [0, at, size][from]; view().setBigUint64(out, BigInt(at), true); return OK; },
    path_filestat_get: (_, __, path, length, out) => (isFile(path, length) ? stat(out, false) : MISSING),
    path_open: (_, __, path, length, ___, ____, _____, ______, out) => { if (!isFile(path, length)) return MISSING; at = 0; view().setUint32(out, 4, true); return OK; },
    proc_exit: (status) => { exit = status; throw calls; },
  };
  const program = new WebAssembly.Instance(code, { wasi_snapshot_preview1: calls });
  memory = program.exports.memory;
  const from = performance.now();
  try { program.exports._start(); } catch (error) { if (error !== calls) { exit = 1; said[2].push(encoder.encode(String(error))); } }
  const time = performance.now() - from;
  return { exit, time, out: join(said[1]), wrong: join(said[2]) };
}

function join(parts) {
  const decoder = new TextDecoder();
  return parts.map((part) => decoder.decode(part, { stream: true })).join("") + decoder.decode();
}

const table = (query) => run([FILE, query]).out.split("\n").slice(1, -1).map((line) => line.split("\t"));

onmessage = async ({ data }) => {
  try {
    await ready;
    const answer = data === null ? null : run([FILE, data]);
    postMessage({
      answer,
      nodes: table("MATCH (n) RETURN id(n), head(labels(n)), n.name LIMIT 60"),
      ties: table("MATCH (a)-[r]->(b) RETURN id(a), type(r), id(b) LIMIT 200"),
    });
  } catch (error) { postMessage({ failed: String(error) }); }
};
