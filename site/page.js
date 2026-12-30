import { Ropes, draw } from "./rope.js";

const $ = (selector) => document.querySelector(selector);
const make = (tag, text, name) => { const e = document.createElement(tag); if (text !== undefined) e.textContent = text; if (name) e.className = name; return e; };
const calm = matchMedia("(prefers-reduced-motion: reduce)");
const seen = (element, run, margin = "0px") => new IntersectionObserver((all) => run(all.at(-1).isIntersecting), { rootMargin: margin }).observe(element);

const draws = (tag, set) => { const e = document.createElementNS("http://www.w3.org/2000/svg", tag); for (const k in set) e.setAttribute(k, set[k]); return e; };

// What a copied command does to the picture above it.
const copied = new Map();

/* The rope */
{
  const canvas = $("#rope"), button = $("#pull"), ropes = new Ropes();
  const hex = (text) => [1, 3, 5].map((i) => parseInt(text.slice(i, i + 2), 16) / 255);
  const paint = draw(canvas, ropes, [
    { main: hex("#f9c936"), mark: hex("#0b6b5e"), shade: hex("#6b3f05") },
    { main: hex("#f7a0b4"), mark: hex("#fff6ea"), shade: hex("#6d1f3e") },
  ]);
  const LOOSE = 0.12, TIGHT = 0.86;
  let unit = 1, visible = true, running = false, last = 0, from = null;

  const show = () => paint((unit * 2) / canvas.clientWidth, (unit * 2) / canvas.clientHeight);
  const resize = () => {
    const sharp = Math.min(devicePixelRatio, 2);
    canvas.width = Math.round(canvas.clientWidth * sharp);
    canvas.height = Math.round(canvas.clientHeight * sharp);
    unit = Math.min(canvas.clientWidth / 2.45, canvas.clientHeight / 1.75);
    show();
  };
  const frame = (now) => {
    const steps = Math.min(4, Math.max(1, Math.round((now - last) / 8.3)));
    last = now;
    for (let i = 0; i < steps; i++) ropes.step();
    show();
    running = visible && (ropes.held !== null || ropes.moved > 0.0004);
    if (running) requestAnimationFrame(frame);
  };
  const wake = () => { if (!running && visible) { running = true; last = performance.now(); requestAnimationFrame(frame); } };
  const pull = (to) => {
    ropes.want = to;
    const tight = to > 0.5;
    button.textContent = tight ? "Let it go" : "Pull it tight";
    button.setAttribute("aria-pressed", String(tight));
    if (calm.matches && !ropes.held) { for (let i = 0; i < 500; i++) ropes.step(); show(); } else wake();
  };
  const place = (event) => {
    const box = canvas.getBoundingClientRect();
    return [(event.clientX - box.left - box.width / 2) / unit, (box.top + box.height / 2 - event.clientY) / unit];
  };
  const nearest = ([x, y]) => {
    let best = null, far = 0.3;
    x = Math.max(-3.2, Math.min(3.2, x));
    for (let i = 0; i < ropes.now.length; i += 3) {
      const away = Math.hypot(ropes.now[i] - x, ropes.now[i + 1] - y);
      if (away < far) { far = away; best = i / 3; }
    }
    return best;
  };

  if (paint) {
    ropes.want = ropes.pull = LOOSE;
    for (let i = 0; i < 160; i++) ropes.step();
    ropes.rest = ropes.now.slice();
    copied.set($("header"), () => pull(TIGHT));
    new ResizeObserver(resize).observe(canvas);
    seen(canvas, (now) => { visible = now; if (now) wake(); });
    button.onclick = () => pull(ropes.want > 0.5 ? LOOSE : TIGHT);
    canvas.onpointerdown = (event) => {
      const at = place(event), point = nearest(at);
      if (point === null) return;
      canvas.setPointerCapture(event.pointerId);
      canvas.classList.add("held");
      const x = ropes.now[point * 3];
      from = { x: at[0], own: x, side: Math.sign(x) || 1, want: ropes.want, pull: ropes.pull, knot: Math.abs(x) < 1 };
      ropes.held = { point, x, y: at[1] };
      wake();
    };
    canvas.onpointermove = (event) => {
      const at = place(event);
      if (!ropes.held) { canvas.classList.toggle("near", nearest(at) !== null); return; }
      ropes.held.y = Math.max(-0.75, Math.min(0.75, at[1]));
      if (from.knot) { ropes.held.x = Math.max(-1.2, Math.min(1.2, at[0])); wake(); return; }
      // A strand slides along with its end, and the hand only decides how far.
      pull(Math.max(0, Math.min(0.92, from.want + (at[0] - from.x) * from.side)));
      ropes.held.x = from.own + (ropes.want - from.pull) * from.side;
    };
    canvas.onpointerup = canvas.onpointercancel = () => {
      if (!ropes.held) return;
      ropes.held = null;
      canvas.classList.remove("held");
      pull(ropes.want > 0.5 ? ropes.want : LOOSE);
    };
  } else {
    canvas.classList.add("still");
    button.hidden = true;
  }
}

/* The commands */
for (const button of document.querySelectorAll("[data-copy]"))
  button.onclick = async () => {
    copied.get(button.closest("header, footer"))?.();
    try { await navigator.clipboard.writeText(button.dataset.copy); button.textContent = "Copied"; }
    catch { getSelection().selectAllChildren(button.previousElementSibling); button.textContent = "Selected"; }
    setTimeout(() => { button.textContent = "Copy"; }, 1600);
  };

/* The live database */
{
  const QUESTIONS = [
    ["What does a climber tie?", "MATCH (k:Knot)-[:GOOD_FOR]->(:Job {name: 'Climbing'})\nRETURN k.name AS knot, k.kind AS kind"],
    ["What helps at sea and in camp?", "MATCH (:Job {name: 'Sailing'})<-[:GOOD_FOR]-(k)\n      -[:GOOD_FOR]->(:Job {name: 'Camping'})\nRETURN k.name AS knot"],
    ["What comes before a Prusik?", "MATCH way = (:Knot {name: 'Prusik'})-[:BUILDS_ON*]->(k)\nRETURN length(way) AS steps, k.name AS knot"],
    ["Tie a new one", "MATCH (b:Knot {name: 'Bowline'})\nMERGE (n:Knot {name: 'Running bowline'})\nMERGE (n)-[:BUILDS_ON]->(b)\nRETURN n.name AS new, b.name AS from"],
    ["How does it find them?", "PROFILE MATCH (k:Knot {name: 'Bowline'})-[:GOOD_FOR]->(j)\nRETURN j.name"],
  ];
  const query = $("#query"), status = $("#status"), answer = $("#answer"), run = $("#run"), svg = $("#graph");
  const spots = new Map(), small = matchMedia("(max-width: 52rem)").matches, W = small ? 440 : 640, H = small ? 640 : 700;
  // Places for the first graph, searched so that nothing lies on a name. Other nodes find their own.
  const PLACES = small
    ? {"Overhand knot":[137,378], "Figure-eight knot":[150,225], "Reef knot":[52,274], "Constrictor knot":[232,31], Bowline:[388,175], "Figure-eight loop":[237,327], "Alpine butterfly":[357,582], "Sheet bend":[370,47], "Zeppelin bend":[71,507], "Double fisherman's":[158,584], "Clove hitch":[297,230], Prusik:[261,534], "Taut-line hitch":[362,454], Climbing:[235,431], Sailing:[192,117], Camping:[385,325], Parcels:[78,137], "Running bowline": [335, 112]}
    : {"Overhand knot":[325,528], "Figure-eight knot":[301,356], "Reef knot":[409,421], "Constrictor knot":[550,490], Bowline:[412,55], "Figure-eight loop":[173,252], "Alpine butterfly":[86,318], "Sheet bend":[232,110], "Zeppelin bend":[200,639], "Double fisherman's":[115,551], "Clove hitch":[458,353], Prusik:[40,406], "Taut-line hitch":[562,44], Climbing:[217,421], Sailing:[370,214], Camping:[498,196], Parcels:[418,586]};
  svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
  let worker = null, timer = 0;

  const buttons = QUESTIONS.map(([question, text]) => {
    const item = make("li"), button = make("button", question);
    button.type = "button";
    button.onclick = () => { write(text); ask(); };
    item.append(button);
    $("#questions").append(item);
    return button;
  });
  const PARTS = /('(?:[^'\\]|\\.)*'?|"(?:[^"\\]|\\.)*"?)|(\/\/.*)|(:\s*[A-Za-z_]\w*)|\b(MATCH|OPTIONAL|WHERE|RETURN|CREATE|MERGE|SET|DELETE|DETACH|REMOVE|WITH|UNWIND|ORDER|BY|LIMIT|SKIP|DISTINCT|AS|AND|OR|NOT|IN|UNION|EXPLAIN|PROFILE|ASC|DESC|IS|NULL|CASE|WHEN|THEN|ELSE|END|EXISTS|STARTS|ENDS|CONTAINS)\b/gi;
  const mark = () => {
    buttons.forEach((b, i) => b.setAttribute("aria-pressed", String(QUESTIONS[i][1] === query.value)));
    const parts = [];
    let from = 0;
    for (const found of query.value.matchAll(PARTS)) {
      parts.push(query.value.slice(from, found.index), make(found[1] ? "q" : found[4] ? "b" : found[2] ? "i" : "u", found[0]));
      from = found.index + found[0].length;
    }
    // The space gives a last empty line its height.
    $("#paint").replaceChildren(...parts, `${query.value.slice(from)} `);
  };
  const write = (text) => { query.value = text; mark(); };

  function start() {
    worker = new Worker("worker.js");
    worker.onmessage = ({ data }) => { clearTimeout(timer); run.disabled = false; show(data); };
    worker.onerror = () => stop("The database could not be loaded here.");
    return worker;
  }
  function ask() {
    if (!worker) {
      start();
      status.textContent = "Loading dugum, 0.8 MB…";
      timer = setTimeout(() => stop("The database took too long to load."), 60000);
    } else {
      status.textContent = "Running…";
      timer = setTimeout(() => { stop("Stopped after 10 seconds. The first graph is back."); start().postMessage(null); }, 10000);
    }
    run.disabled = true;
    worker.postMessage(query.value);
  }
  function stop(why) {
    clearTimeout(timer);
    worker?.terminate();
    worker = null;
    run.disabled = false;
    answer.replaceChildren();
    status.textContent = why;
  }

  function show({ failed, answer: result, nodes, ties }) {
    if (failed) return stop("The database could not be loaded here.");
    if (!result) return paint(nodes, ties, new Set());
    answer.replaceChildren();
    answer.scrollTop = 0;
    // What the query names is part of the answer too.
    const said = new Set(query.value.match(/'(?:[^'\\]|\\.)*'/g));
    if (result.exit) {
      answer.append(make("p", result.wrong.replace(/^error: /, "").trim(), "wrong"));
      status.textContent = "dugum refused this query.";
    } else {
      const [head, ...rows] = result.out.split("\n").slice(0, -1).map((line) => line.split("\t"));
      if (head) {
        const table = make("table"), top = table.createTHead().insertRow(), body = table.createTBody();
        for (const name of head) { const cell = make("th", name); cell.scope = "col"; top.append(cell); }
        for (const row of rows.slice(0, 100)) {
          const line = body.insertRow();
          for (const cell of row) { said.add(cell); line.insertCell().textContent = plain(cell); }
        }
        answer.append(table);
      }
      const count = rows.length === 1 ? "1 row" : `${rows.length.toLocaleString("en")} rows`;
      status.textContent = `${head ? count : "Done"} in ${result.time.toFixed(1)} ms, with opening and closing the file${rows.length > 100 ? ". The first 100 are shown" : ""}.`;
    }
    paint(nodes, ties, said);
  }
  const plain = (cell) => (/^'.*'$/.test(cell) ? cell.slice(1, -1).replace(/\\(.)/g, "$1") : cell);

  // Every node has a spot that it keeps, and new ones look for one near their neighbors.
  function arrange(nodes, ties) {
    const ids = new Set(nodes.map(([id]) => id));
    for (const id of spots.keys()) if (!ids.has(id)) spots.delete(id);
    const fresh = nodes.filter(([id]) => !spots.has(id));
    if (!fresh.length) return;
    const all = spots.size === 0;
    fresh.forEach(([id], i) => {
      const friend = ties.map(([a, , b]) => (a === id ? b : b === id ? a : null)).find((other) => other !== null && spots.has(other));
      const near = spots.get(friend) ?? { x: W / 2, y: H / 2 }, turn = i * 2.4;
      const far = friend === undefined || all ? 30 + 14 * i : 70;
      const [, label, name] = fresh[i], r = label === "'Job'" ? 15 : 10;
      // About as much room as the circle and the name below it take.
      const own = PLACES[plain(name)];
      spots.set(id, { r, half: Math.max(r, plain(name).length * (r === 15 ? 5.6 : 4.9)) + 4, x: own ? own[0] : near.x + Math.cos(turn) * far, y: own ? own[1] : near.y + Math.sin(turn) * far, fresh: !own });
    });
    const list = nodes.map(([id]) => spots.get(id));
    if (!list.some((a) => a.fresh)) return;
    for (let round = 0; round < 500; round++) {
      const heat = 12 * (1 - round / 500) + 0.4;
      for (const a of list) { a.dx = (W / 2 - a.x) * 0.01; a.dy = (H / 2 - a.y) * 0.008; }
      for (const a of list) for (const b of list) {
        if (a === b) continue;
        // Names are wide, so nodes stay further apart from side to side.
        const x = (a.x - b.x) / 1.5, y = a.y - b.y, far = Math.max(8, Math.hypot(x, y)), push = (small ? 9000 : 16000) / (far * far);
        a.dx += (x / far) * push; a.dy += (y / far) * push;
      }
      for (const [from, , to] of ties) {
        const a = spots.get(from), b = spots.get(to);
        if (!a || !b || a === b) continue;
        const x = b.x - a.x, y = b.y - a.y, far = Math.hypot(x, y) || 1, by = (far - (small ? 95 : 120)) * 0.05;
        a.dx += (x / far) * by; a.dy += (y / far) * by; b.dx -= (x / far) * by; b.dy -= (y / far) * by;
      }
      for (const a of list) {
        if (!a.fresh) continue;
        const far = Math.hypot(a.dx, a.dy) || 1, go = Math.min(far, heat) / far;
        a.x += a.dx * go;
        a.y += a.dy * go;
      }
      // Names must not lie on each other.
      for (const a of list) for (const b of list) {
        if (a === b || !a.fresh) continue;
        const x = a.half + b.half - Math.abs(a.x - b.x), y = 50 - Math.abs(a.y - b.y);
        if (x <= 0 || y <= 0) continue;
        if (y < x) a.y += (a.y < b.y ? -y : y) * 0.5; else a.x += (a.x < b.x ? -x : x) * 0.5;
      }
      for (const a of list) {
        if (!a.fresh) continue;
        a.x = Math.max(a.half, Math.min(W - a.half, a.x));
        a.y = Math.max(20, Math.min(H - 40, a.y));
      }
    }
    for (const a of list) a.fresh = false;
  }

  function paint(nodes, ties, said) {
    arrange(nodes, ties);
    const lit = new Set(nodes.filter(([, , name]) => said.has(name)).map(([id]) => id)), some = lit.size > 0;
    svg.replaceChildren();
    const names = [], taken = nodes.map(([id]) => spots.get(id)).map((a) => [a.x - a.half, a.y - a.r - 2, a.x + a.half, a.y + a.r + 24]);
    for (const [from, kind, to] of ties) {
      const a = spots.get(from), b = spots.get(to);
      if (!a || !b || a === b) continue;
      const word = plain(kind), on = some && lit.has(from) && lit.has(to), g = draws("g", { class: `tie ${/^\w+$/.test(word) ? word : ""}${some && !on ? " pale" : ""}` });
      const x = (a.x + b.x) / 2 + (b.y - a.y) * 0.1, y = (a.y + b.y) / 2 - (b.x - a.x) * 0.1;
      // The arrow ends at the edge of the circle, in the direction in which the curve comes in.
      const far = Math.hypot(b.x - x, b.y - y) || 1, u = (b.x - x) / far, v = (b.y - y) / far, tip = b.r + 3, foot = tip + 13;
      const at = (back, side) => `${b.x - u * back - v * side},${b.y - v * back + u * side}`, d = `M${a.x} ${a.y}Q${x} ${y} ${at(foot - 2, 0)}`;
      g.append(draws("path", { d }), draws("path", { d }), draws("polygon", { points: `${at(tip, 0)} ${at(foot, 7)} ${at(foot, -7)}` }));
      svg.append(g);
      // The name of a tie is there if some part of the way has room for it.
      const half = word.length * 3.9, room = on && [0.5, 0.42, 0.58, 0.34, 0.66, 0.26, 0.74].map((t) => {
        const p = (1 - t) ** 2 * a.x + 2 * t * (1 - t) * x + t * t * b.x, q = (1 - t) ** 2 * a.y + 2 * t * (1 - t) * y + t * t * b.y;
        return [p - half, q - 8, p + half, q + 8];
      }).find((box) => box[0] > 0 && box[2] < W && !taken.some((c) => box[0] < c[2] && box[2] > c[0] && box[1] < c[3] && box[3] > c[1]));
      if (room) {
        taken.push(room);
        const name = draws("text", { x: room[0] + half, y: room[1] + 12 }), top = draws("g", { class: "tie", "aria-hidden": "true" });
        name.textContent = word;
        top.append(name);
        names.push(top);
      }
    }
    nodes.forEach(([id, label, name], i) => {
      const { x, y, r } = spots.get(id), kind = plain(label), title = name === "null" ? kind : plain(name);
      const g = draws("g", { class: `node ${/^\w+$/.test(kind) ? kind : ""}${some && !lit.has(id) ? " pale" : ""}`, role: "button", tabindex: i ? -1 : 0, "aria-label": `${title}, ${kind}` });
      const text = draws("text", { x, y: y + r + 19 });
      text.textContent = title;
      g.append(draws("circle", { cx: x, cy: y, r }), text);
      g.onclick = () => { if (!run.disabled) { write(`${name === "null" ? `MATCH (n)-[tie]-(other) WHERE id(n) = ${id}` : `MATCH (n${/^\w+$/.test(kind) ? `:${kind}` : ""} {name: ${name}})-[tie]-(other)`}\nRETURN type(tie) AS tie, other.name AS other`); ask(); } };
      svg.append(g);
    });
    svg.append(...names);
  }
  svg.onkeydown = (event) => {
    const all = [...svg.querySelectorAll(".node")], i = all.indexOf(document.activeElement), by = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];
    if (i < 0) return;
    if (by) { all[i].setAttribute("tabindex", -1); const next = all[(i + by + all.length) % all.length]; next.setAttribute("tabindex", 0); next.focus(); }
    else if (event.key === "Enter" || event.key === " ") all[i].onclick();
    else return;
    event.preventDefault();
  };

  write(QUESTIONS[0][1]);
  query.oninput = mark;
  query.onkeydown = (event) => { if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) { event.preventDefault(); if (!run.disabled) ask(); } };
  $("#form").onsubmit = (event) => { event.preventDefault(); ask(); };
  let begun = false;
  seen($("#questions"), (now) => { if (now && !begun) { begun = true; if (!worker) ask(); } });
}

/* The way to the files */
{
  const small = matchMedia("(max-width: 52rem)").matches, svg = $("#way"), people = $("#people");
  // Each thing with its kind, and its place on a wide and on a narrow screen.
  const THINGS = {
    Ada: ["Person", 50, 90, 90, 30], Cleo: ["Person", 50, 235, 215, 30], Bob: ["Person", 50, 400, 335, 30],
    Design: ["Group", 185, 50, 75, 108], Staff: ["Group", 290, 170, 150, 182], Board: ["Group", 185, 290, 240, 108], Guests: ["Group", 185, 400, 335, 108],
    Plans: ["Folder", 415, 50, 50, 264], Handbook: ["Folder", 415, 170, 145, 264], Salaries: ["Folder", 415, 290, 245, 264], Lobby: ["Folder", 415, 400, 335, 264], Holidays: ["Folder", 540, 235, 205, 342],
    "roof.pdf": ["File", 665, 50, 40, 420], "rules.md": ["File", 665, 145, 117, 420], "2027.csv": ["File", 665, 235, 195, 420], "pay.xlsx": ["File", 665, 315, 270, 420], "wifi.txt": ["File", 665, 400, 342, 420],
  };
  const TIES = [
    ["Ada", "Design", 1], ["Cleo", "Board", 1], ["Bob", "Guests", 1], ["Design", "Staff", 1], ["Board", "Staff", 1],
    ["Design", "Plans", 2], ["Staff", "Handbook", 2], ["Board", "Salaries", 2], ["Guests", "Lobby", 2],
    ["Handbook", "Holidays", 3], ["Plans", "roof.pdf", 3], ["Handbook", "rules.md", 3], ["Holidays", "2027.csv", 3], ["Salaries", "pay.xlsx", 3], ["Lobby", "wifi.txt", 3],
  ];
  const SHAPES = { Person: "M-14 0a14 14 0 1 0 28 0a14 14 0 1 0-28 0z", Group: "M0-15L14-7V8L0 16L-14 8V-7z", Folder: "M-16-11H-5L-1-6H16V12H-16z", File: "M-10-14H4L11-7V14H-10z" };
  // The SQL is long, so a narrow screen shows it only to those who ask for it.
  $("#sql").open = !small;
  svg.setAttribute("viewBox", small ? "8 10 372 450" : "34 28 664 410");
  const at = (name) => THINGS[name].slice(small ? 3 : 1, small ? 5 : 3), parts = new Map();
  for (const tie of TIES) {
    const [[x1, y1], [x2, y2]] = [at(tie[0]), at(tie[1])], g = draws("g", {});
    g.append(draws("line", { x1, y1, x2, y2 }), draws("line", { x1, y1, x2, y2, pathLength: 1, class: "lit" }));
    svg.append(g);
    parts.set(tie, g);
  }
  for (const name in THINGS) {
    const [x, y] = at(name), g = draws("g", { class: THINGS[name][0], transform: `translate(${x} ${y})` }), text = draws("text", { y: 34 });
    text.textContent = name;
    g.append(draws("path", { d: SHAPES[THINGS[name][0]], class: "thing" }), text);
    svg.append(g);
    parts.set(name, g);
  }
  const choose = (who) => {
    for (const button of people.children) button.setAttribute("aria-pressed", String(button.textContent === who));
    for (const name of document.querySelectorAll(".who")) name.textContent = `'${who}'`;
    for (const part of parts.values()) part.classList.remove("on");
    const turns = new Map([[who, 0]]), lines = [[0, 1], [], [], [], []];
    const light = (part, turn) => { part.style.setProperty("--turn", turn); part.getBoundingClientRect(); part.classList.add("on"); };
    // A map also gives the things that are added while it is read.
    for (const [name, turn] of turns) {
      light(parts.get(name), turn);
      for (const tie of TIES) if (tie[0] === name) {
        light(parts.get(tie), turn);
        lines[tie[2]].push(turn, turn + 1);
        if (!turns.has(tie[1])) turns.set(tie[1], turn + 1);
      }
    }
    const files = [...turns.keys()].filter((name) => THINGS[name][0] === "File"), last = Math.max(...turns.values());
    svg.setAttribute("aria-label", `People, groups, folders and files. ${who} can open ${files.join(", ")}.`);
    lines[4] = [last, last + 2];
    if (!calm.matches) document.querySelectorAll("#lines span").forEach((line, i) => {
      const from = Math.min(...lines[i]), to = Math.max(...lines[i]);
      line.getAnimations().forEach((old) => old.cancel());
      line.animate([{ background: "#f7c53155" }, { background: "#f7c53155", offset: 0.8 }, { background: "#f7c53100" }], { delay: from * 300, duration: (to - from) * 300 + 250 });
    });
  };
  for (const [name, [kind]] of Object.entries(THINGS)) if (kind === "Person") {
    const button = make("button", name);
    button.type = "button";
    button.onclick = () => choose(name);
    people.append(button);
  }
  people.firstChild.setAttribute("aria-pressed", "true");
  let begun = false;
  seen(svg, (now) => { if (now && !begun) { begun = true; choose("Ada"); } }, "-25% 0px");
}

/* The power cut. The numbers are from the test `a_power_cut_loses_no_confirmed_commit`. */
{
  const COMMITS = [19, 35, 52, 67, 82, 97]; // Each transaction is confirmed at this operation.
  const WORDS = ["None", "One", "Two", "Three", "Four", "Five", "Six"], NTH = ["first", "second", "third", "fourth", "fifth", "sixth"];
  const input = $("#cut"), ticks = Array.from({ length: 110 }, (_, i) => make("i", undefined, COMMITS.includes(i + 1) ? "last" : ""));
  $("#ticks").append(...ticks);
  const show = () => {
    const cut = Number(input.value), done = COMMITS.filter((at) => at <= cut).length, safe = COMMITS[done - 1] ?? 0;
    ticks.forEach((tick, i) => { tick.classList.toggle("safe", i < safe || done === 6 && i < cut); tick.classList.toggle("open", done < 6 && i >= safe && i < cut); });
    const kept = done === 0 ? "No transaction was confirmed yet" : `${WORDS[done]} transaction${done > 1 ? "s were" : " was"} confirmed, and ${done > 1 ? `all ${WORDS[done].toLowerCase()} are` : "it is"} in the file`;
    const next = done < 6 ? ` The ${NTH[done]} is there as a whole or not at all.` : "";
    $("#cut-says").textContent = `The power goes at operation ${cut + 1} of 110. ${kept}.${next}`;
    $(".power").style.setProperty("--cut", cut / 109);
    input.setAttribute("aria-valuetext", `Operation ${cut + 1} of 110, ${done} confirmed`);
  };
  show();
  // The light comes on once from the left. Whoever takes the slider stops that.
  let begun = calm.matches;
  input.oninput = () => { begun = true; $("#cut-says").setAttribute("aria-live", "polite"); show(); };
  if (!begun) { input.value = 0; show(); }
  seen($(".strip"), (now) => {
    if (!now || begun) return;
    begun = true;
    const start = performance.now();
    const grow = (time) => {
      if ($("#cut-says").hasAttribute("aria-live")) return;
      const part = Math.min(1, Math.max(0, time - start) / 1600);
      input.value = Math.round(58 * (1 - (1 - part) ** 3));
      show();
      if (part < 1) requestAnimationFrame(grow);
    };
    requestAnimationFrame(grow);
  }, "-15% 0px");
}

/* The cloth. The numbers are the scenarios in the folders of tests/tck. */
{
  const STRIPES = [
    ["Dates, times and durations", 1004, "#f7c531"], ["Lists and quantifiers", 789, "#12806f"], ["Matching patterns", 512, "#f59bb0"],
    ["Logic and comparison", 400, "#2b7f9e"], ["Sorting and limits", 367, "#e9a800"], ["Changing the graph", 280, "#5fb8a8"],
    ["Texts, numbers and maps", 260, "#d9657f"], ["Shaping results", 189, "#12806f"], ["Aggregation and graph functions", 96, "#f7c531"],
  ];
  const canvas = $("#cloth"), list = $("#stripes");
  const ALL = 3897;
  let only = -1, shown = calm.matches ? ALL : 0, across, w, h, pen;
  // Draws the stitches from one number to another.
  const knit = (from, to) => {
    let stitch = 0;
    STRIPES.forEach(([, count, color], stripe) => {
      const first = Math.max(from, stitch), end = Math.min(to, stitch + count);
      stitch += count;
      if (first >= end) return;
      pen.globalAlpha = only < 0 || only === stripe ? 1 : 0.16;
      // The inside of the cloth is dark, so nothing shines through between the stitches.
      pen.fillStyle = "#04211f";
      for (let i = first; i < end; i++) pen.fillRect((i % across) * w - 0.5, (Math.floor(i / across) + 0.45) * h, w + 1, h);
      // Each strand has a dark edge, its color, and a little light.
      for (const [shade, thick, shift] of [["#04211f", 0.46, 0], [color, 0.35, 0], ["rgb(255 255 255 / 0.3)", 0.07, -0.05]]) {
        pen.strokeStyle = shade;
        pen.lineWidth = w * thick;
        pen.beginPath();
        for (let i = first; i < end; i++) {
          const x = (i % across) * w, y = Math.floor(i / across) * h, s = shift * w;
          pen.moveTo(x + w * 0.2 + s, y + h * 0.26); pen.lineTo(x + w * 0.42 + s, y + h * 1.12);
          pen.moveTo(x + w * 0.8 + s, y + h * 0.26); pen.lineTo(x + w * 0.58 + s, y + h * 1.12);
        }
        pen.stroke();
      }
    });
  };
  const again = () => { pen.clearRect(0, 0, canvas.width, canvas.height); knit(0, shown); };
  const size = () => {
    const wide = canvas.clientWidth, sharp = Math.min(devicePixelRatio, 2);
    across = Math.max(64, Math.min(150, Math.floor(wide / 13)));
    [w, h] = [wide / across, (wide / across) * 0.8];
    const high = Math.ceil(ALL / across) * h + h * 0.5;
    canvas.style.height = `${high}px`;
    canvas.width = Math.round(wide * sharp);
    canvas.height = Math.round(high * sharp);
    pen = canvas.getContext("2d");
    pen.scale(sharp, sharp);
    pen.lineCap = "round";
    again();
  };
  const show = (stripe) => {
    if (stripe === only) return;
    only = stripe;
    [...list.children].forEach((item, i) => item.classList.toggle("on", i === only));
    again();
  };
  STRIPES.forEach(([name, count, color], i) => {
    const item = make("li", name);
    item.style.setProperty("--yarn", color);
    item.append(make("b", count.toLocaleString("en")));
    item.onpointerenter = () => show(i);
    item.onpointerleave = () => show(-1);
    list.append(item);
  });
  canvas.onpointermove = canvas.onpointerdown = (event) => {
    let left = Math.floor(event.offsetY / h) * across + Math.floor(event.offsetX / w);
    show(left < 0 || left >= shown ? -1 : STRIPES.findIndex(([, count]) => (left -= count) < 0));
  };
  canvas.onpointerleave = () => show(-1);
  let width = 0;
  new ResizeObserver(() => { if (canvas.clientWidth !== width) { width = canvas.clientWidth; requestAnimationFrame(size); } }).observe(canvas);
  let begun = calm.matches;
  seen(canvas, (now) => {
    if (!now || begun || !pen) return;
    begun = true;
    const start = performance.now();
    const grow = (time) => {
      const to = Math.min(ALL, Math.round((ALL * Math.max(0, time - start)) / 2200)), from = shown;
      shown = to;
      // A new row lies on the one before, so a part of that is drawn again.
      knit(Math.max(0, from), to);
      if (to < ALL) requestAnimationFrame(grow);
    };
    requestAnimationFrame(grow);
  }, "-10% 0px");
}

/* The times, from 0.01 ms to 100 s */
{
  const part = (ms) => `${Math.max(0, (Math.log10(ms) + 2) / 7) * 100}%`;
  for (const [text, ms] of [["0.1 ms", 0.1], ["10 ms", 10], ["1 s", 1000], ["100 s", 100000]]) {
    const mark = make("span", text);
    mark.style.left = part(ms);
    if (ms === 100000) mark.style.translate = "-100% 0";
    $(".scale").append(mark);
  }
  const rows = [...document.querySelectorAll("#times tbody tr")].map((row) => {
    const cell = row.insertCell(), bar = make("div", undefined, "bar"), fill = make("i"), ms = Number(row.dataset.ms);
    cell.setAttribute("aria-hidden", "true");
    fill.style.width = part(ms);
    bar.append(fill);
    cell.append(bar);
    return { ms, fill, time: row.cells[1], text: row.cells[1].textContent };
  });
  let start = 0, running = false, begun = calm.matches;
  const tick = (now) => {
    const past = Math.max(0.01, now - start);
    running = false;
    for (const { ms, fill, time, text } of rows) {
      const done = past >= ms;
      fill.style.width = part(done ? ms : past);
      time.textContent = done ? text : past < 1000 ? `${Math.round(past)} ms` : `${(past / 1000).toFixed(1)} s`;
      running ||= !done;
    }
    if (running) requestAnimationFrame(tick);
  };
  const race = () => { start = performance.now(); if (!running) { running = true; requestAnimationFrame(tick); } };
  $("#race").onclick = race;
  seen($("#times"), (now) => { if (now && !begun) { begun = true; race(); } }, "-25% 0px");
}

/* The film of dugum serve. A phone gets a picture, as the film would be too small to read. */
if (!matchMedia("(max-width: 36rem)").matches) {
  const film = document.createElement("video"), button = $("#play"), dark = matchMedia("(prefers-color-scheme: dark)");
  let stopped = calm.matches, visible = false;
  Object.assign(film, { muted: true, loop: true, playsInline: true, preload: "none" });
  film.setAttribute("aria-label", "A film of the page of dugum serve: a query is written, its graph grows by two nodes, and a second query gives a table.");
  const set = () => {
    button.textContent = stopped ? "Play" : "Pause";
    if (!visible || stopped) { film.pause(); return; }
    const file = `serve-${dark.matches ? "dark" : "light"}.mp4`;
    if (film.getAttribute("src") !== file) film.src = file;
    // A browser may refuse to start it. The picture stays then, and the button starts it.
    film.play().catch((error) => { if (error.name === "NotAllowedError") { stopped = true; button.textContent = "Play"; } });
  };
  film.onplaying = () => film.classList.add("on");
  film.onerror = () => { film.remove(); button.hidden = true; };
  dark.onchange = () => { film.classList.remove("on"); set(); };
  button.onclick = () => { stopped = !stopped; set(); };
  button.hidden = false;
  $(".film picture").after(film);
  seen($(".film"), (now) => { visible = now; set(); }, "-10% 0px");
}

/* The two nodes that the last command makes */
{
  const small = matchMedia("(max-width: 52rem)").matches, W = small ? 360 : 1200, H = small ? 150 : 210, r = small ? 46 : 74;
  const svg = $("#two"), ends = [{ name: "Ada", x: r, y: r }, { name: "Charles", x: W - r, y: r }];
  const rope = draws("path", {}), braid = draws("path", {}), head = draws("polygon", {}), word = draws("text", {});
  let part = calm.matches ? 1 : 0;
  svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
  word.textContent = "KNOWS";
  svg.append(rope, braid, head, word);

  // The rope hangs lower when the nodes are near each other. Only its first part is there while it grows.
  const show = () => {
    const [a, b] = ends, mid = { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 + H * 0.35 + (W - Math.hypot(b.x - a.x, b.y - a.y)) * 0.12 };
    const far = Math.hypot(b.x - mid.x, b.y - mid.y) || 1, u = (b.x - mid.x) / far, v = (b.y - mid.y) / far, long = small ? 20 : 34;
    const back = (by, side = 0) => ({ x: b.x - u * by - v * side, y: b.y - v * by + u * side }), end = back(r + long);
    const mix = (p, q) => ({ x: p.x + (q.x - p.x) * part, y: p.y + (q.y - p.y) * part }), turn = mix(a, mid), stop = mix(turn, mix(mid, end));
    for (const path of [rope, braid]) path.setAttribute("d", `M${a.x} ${a.y}Q${turn.x} ${turn.y} ${stop.x} ${stop.y}`);
    head.setAttribute("points", [back(r + 5), back(r + long + 1, long * 0.55), back(r + long + 1, -long * 0.55)].map(({ x, y }) => `${x},${y}`).join(" "));
    word.setAttribute("x", (a.x + 2 * mid.x + end.x) / 4);
    word.setAttribute("y", (a.y + 2 * mid.y + end.y) / 4 + (small ? 27 : 40));
    head.style.opacity = word.style.opacity = part < 1 ? 0 : 1;
    for (const { g, x, y } of ends) g.setAttribute("transform", `translate(${x} ${y})`);
  };
  for (const end of ends) {
    const g = draws("g", {}), text = draws("text", { y: small ? 6 : 8 });
    end.g = g;
    text.textContent = end.name;
    g.append(draws("circle", { r }), text);
    svg.append(g);
    g.onpointerdown = (event) => { g.setPointerCapture(event.pointerId); event.preventDefault(); };
    g.onpointermove = (event) => {
      if (!g.hasPointerCapture(event.pointerId)) return;
      const box = svg.getBoundingClientRect(), scale = W / box.width;
      end.x = Math.max(r, Math.min(W - r, (event.clientX - box.left) * scale));
      end.y = Math.max(r, Math.min(H - r * 0.6, (event.clientY - box.top) * scale));
      show();
    };
  }
  let start = 0, growing = false;
  const grow = (now) => {
    const t = Math.min(1, Math.max(0, now - start) / 900);
    part = 1 - (1 - t) ** 3;
    show();
    growing = t < 1;
    if (growing) requestAnimationFrame(grow);
  };
  const join = () => { if (calm.matches) return; start = performance.now(); if (!growing) { growing = true; requestAnimationFrame(grow); } };
  copied.set($("footer"), join);
  show();
  let begun = false;
  seen(svg, (now) => { if (now && !begun) { begun = true; join(); } }, "-15% 0px");
}
