"use strict";

// The page of `dugum serve`. Data from the database is only ever shown as text, never as
// HTML.

const $ = (id) => document.getElementById(id);
const IS_MAC = /Mac|iP/.test(navigator.platform);
const RUN_KEY = IS_MAC ? "⌘ Return" : "Ctrl Enter";
/** Up to here, a node is a card with its name in it. More of them would hide each other. */
const MOST_CARDS = 300;
/**
 * The colors of labels on a light and on a dark page. Each is clear on its background (3 to
 * 1 or more), and neighbors in the list stay different for people who are color blind. A
 * label also has a shape, so nobody has to rely on the color.
 */
const COLORS = {
  light: ["#2c5ab4", "#8d390b", "#23a38a", "#8d326b", "#ad8320", "#955ce8", "#4aa658", "#9a3127"],
  dark: ["#3673cb", "#eb5e20", "#3db497", "#bb3893", "#a0831f", "#9d62dc", "#35b13b", "#af5658"],
};
/** Outlines around 0, 0 that reach about 1 far. */
const SHAPES = [
  "M-1 0a1 1 0 1 0 2 0a1 1 0 1 0-2 0Z",
  "M-.65-.9H.65Q.9-.9.9-.65V.65Q.9.9.65.9H-.65Q-.9.9-.9.65V-.65Q-.9-.9-.65-.9Z",
  "M0-1.15 1.15 0 0 1.15-1.15 0Z",
  "M0-1.1 1.15.9H-1.15Z",
  "M-.55-.98H.55L1.12 0 .55.98H-.55L-1.12 0Z",
];
const PATHS = SHAPES.map((shape) => new Path2D(shape));

/** Makes an element. A key that starts with `on` is a listener. */
function make(tag, given = {}, ...children) {
  const made = document.createElement(tag);
  for (const [key, value] of Object.entries(given)) {
    if (key.startsWith("on")) made.addEventListener(key.slice(2), value);
    else if (key in made && key !== "role") made[key] = value;
    else made.setAttribute(key, value);
  }
  made.append(...children.filter((child) => child !== null));
  return made;
}

const store = {
  // What is chosen in the settings is for every database, all else for this one.
  key: (name) => (name === "settings" ? "dugum:settings" : `dugum:${$("file").textContent}:${name}`),
  get(name, otherwise) {
    try {
      return JSON.parse(localStorage.getItem(this.key(name))) ?? otherwise;
    } catch {
      return otherwise;
    }
  },
  set(name, value) {
    try {
      localStorage.setItem(this.key(name), JSON.stringify(value));
    } catch {
      // Without room or permission, the page only forgets it.
    }
  },
};

// Settings. Their fields hold them, with what is allowed and what is usual.

const fields = [...document.querySelectorAll("[data-setting]")];
const setting = (name) => fields.find((field) => field.dataset.setting === name).value;
function choose(field, value) {
  if ([...field.options].some((option) => option.value === value)) field.value = value;
}
const chosen = store.get("settings", {});
for (const field of fields) choose(field, chosen[field.dataset.setting]);
/** How many nodes the graph shows. */
const mostNodes = () => Number(setting("nodes"));
/** How many relationships a double click on a node brings. */
const mostExpanded = () => Number(setting("near"));

const lessMotion = matchMedia("(prefers-reduced-motion: reduce)");
const isCalm = () => lessMotion.matches || setting("motion") === "off";

const systemDark = matchMedia("(prefers-color-scheme: dark)");
const isDark = () => document.documentElement.dataset.theme === "dark";
function showTheme() {
  const theme = setting("theme") === "system" ? (systemDark.matches ? "dark" : "light") : setting("theme");
  document.documentElement.dataset.theme = theme;
  $("theme").title = `Switch to the ${theme === "dark" ? "light" : "dark"} theme`;
  $("theme").setAttribute("aria-label", $("theme").title);
}
showTheme();

/** The shape of a label in its color. */
function dot(label) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  svg.setAttribute("viewBox", "-1.3 -1.3 2.6 2.6");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add("dot");
  path.setAttribute("d", SHAPES[shapeOf(label)]);
  path.style.fill = colorOfLabel(label);
  svg.append(path);
  return svg;
}
const cord = () => make("span", { className: "cord", "aria-hidden": "true" });

const plural = (count, one) => `${count.toLocaleString("en")} ${one}${count === 1 ? "" : "s"}`;

/**
 * Asks the database. `nodes` are ids that the query finds in `$nodes`. dugum stops the query
 * when it notices that `signal` has closed the connection.
 */
async function ask(query, parameters = "", nodes = null, signal = null) {
  const parts = [query, parameters];
  if (nodes) parts.push(nodes.join(","));
  try {
    const response = await fetch("/query", { method: "POST", headers: { "X-Dugum": "1" }, body: parts.join("\0"), signal });
    if (!response.ok) return { error: await response.text() };
    return await response.json();
  } catch {
    if (signal?.aborted) return { error: "The query was stopped.", stopped: true };
    return { error: "dugum does not answer.", hint: "Start it again in the terminal, then run the query once more." };
  }
}

// Text of a query

const TOKENS = /(\/\/[^\n]*|\/\*[\s\S]*?(?:\*\/|$))|('(?:\\[\s\S]|[^'\\])*(?:'|$)|"(?:\\[\s\S]|[^"\\])*(?:"|$))|(`[^`]*(?:`|$))|(\$\w+)|(\b\d[\w.]*)|(:[A-Za-z_]\w*)|([A-Za-z_]\w*)|(;)/g;
const KINDS = [null, "note", "text", "name", "parameter", "number", "name", "word", "end"];
const KEYWORDS = "ALL AND ANY AS ASC BY CALL CASE CONSTRAINT CONTAINS CREATE DELETE DESC DETACH DISTINCT DROP ELSE END ENDS EXISTS EXPLAIN FALSE FOR IF IN INDEX INDEXES IS LIMIT MATCH MERGE NONE NOT NULL ON OPTIONAL OR ORDER PROFILE REMOVE REQUIRE RETURN SET SHOW SINGLE SKIP STARTS THEN TRUE UNION UNIQUE UNWIND WHEN WHERE WITH XOR YIELD".split(" ");
const FUNCTIONS = "abs acos asin atan avg ceil coalesce collect cos cot count date datetime datetime.fromEpoch datetime.fromEpochMillis degrees duration duration.between duration.inDays duration.inMonths duration.inSeconds e endNode exp floor head id keys labels last left length localdatetime localtime log lTrim max min nodes percentileCont percentileDisc pi properties radians rand range relationships replace reverse right round rTrim sign sin size split sqrt startNode stDev stDevP substring sum tail tan time toBoolean toFloat toInteger toLower toString toUpper trim type".split(" ");
const IS_KEYWORD = new Set(KEYWORDS);

function* tokens(text) {
  for (const match of text.matchAll(TOKENS)) {
    const at = match.findIndex((part, place) => place > 0 && part !== undefined);
    let kind = KINDS[at];
    if (kind === "word") kind = IS_KEYWORD.has(match[0].toUpperCase()) ? "keyword" : "plain";
    yield { kind, text: match[0], start: match.index, end: match.index + match[0].length };
  }
}

/** The part between two `;` where the caret is. */
function statementAt(text, caret) {
  let start = 0;
  for (const token of tokens(text)) {
    if (token.kind !== "end") continue;
    if (caret <= token.end && text.slice(start, token.start).trim()) return { start, end: token.start };
    if (text.slice(token.end).trim()) start = token.end;
    else return { start, end: token.start };
  }
  return { start, end: text.length };
}

const changesData = (text) => [...tokens(text)].some((token) => token.kind === "keyword" && /^(CREATE|MERGE|SET|DELETE|REMOVE|DROP|CALL)$/i.test(token.text));

/** A name as a query needs it, or null if no query can have it. */
const quoted = (name) => (/^[A-Za-z_]\w*$/.test(name) ? name : name.includes("`") || !name ? null : `\`${name}\``);

// Editor

const editor = $("query");
let wrongAt = null;

function paint() {
  const text = editor.value;
  const parts = [];
  let last = 0;
  for (const { kind, text: part, start, end } of tokens(text)) {
    parts.push(text.slice(last, start), kind === "plain" || kind === "end" ? part : make("span", { className: `t-${kind}` }, part));
    last = end;
  }
  parts.push(text.slice(last), "\n");
  const marks = $("paint");
  marks.replaceChildren(...parts);
  if (wrongAt !== null) underline(marks, wrongAt);
  editor.style.height = "auto";
  editor.style.height = `${editor.scrollHeight + 2}px`;
  marks.scrollTop = editor.scrollTop;
  const isUsed = [...tokens(text)].some((token) => token.kind === "parameter");
  $("parameters-row").hidden = !isUsed;
}

/** Underlines the word at a place, or the last letter before the end. */
function underline(marks, place) {
  const text = editor.value;
  let start = Math.min(place, text.length);
  while (start > 0 && !text.slice(start).trim()) start -= 1;
  const end = start + (/^(\w+|[\s\S])/.exec(text.slice(start))?.[0].length ?? 0);
  const walker = document.createTreeWalker(marks, NodeFilter.SHOW_TEXT);
  let at = 0;
  while (walker.nextNode()) {
    const node = walker.currentNode;
    const next = at + node.data.length;
    if (start < next) {
      const range = document.createRange();
      range.setStart(node, start - at);
      range.setEnd(node, Math.min(end, next) - at);
      range.surroundContents(make("span", { className: "t-wrong" }));
      return;
    }
    at = next;
  }
}

/** The error is about the text as it was, so it goes when the text changes. */
function forgetError() {
  wrongAt = null;
  $("error").hidden = true;
  editor.removeAttribute("aria-invalid");
}

function setQuery(text) {
  editor.value = text;
  forgetError();
  hideHints();
  paint();
}

// Suggestions

/** `nodes` and `links`, the numbers of both, are null until they are counted. The notes are for lists with nothing in them. */
const schema = { labels: [], types: [], indexes: [], names: new Set(), nodes: null, links: null, notes: { labels: "Counting…", types: "Counting…" } };
let hints = [];
let hintAt = 0;

/** What can stand at the caret, and what of it is already written. */
function suggest() {
  const caret = editor.selectionStart;
  if (caret !== editor.selectionEnd) return null;
  const before = editor.value.slice(0, caret);
  const last = [...tokens(before)].at(-1);
  if (last && ["note", "text"].includes(last.kind) && last.end === caret) return null;
  const word = /[\w.]*$/.exec(before)[0];
  const starts = (list, part, kind) => {
    const low = part.toLowerCase();
    const fits = list.filter((name) => name.toLowerCase().startsWith(low) && name !== part);
    return { from: caret - part.length, list: fits.slice(0, 40).map((name) => ({ name, kind })) };
  };
  const named = /[:|]\s*(\w*)$/.exec(before);
  if (named) {
    const open = Math.max(before.lastIndexOf("("), before.lastIndexOf("["), before.lastIndexOf("{"));
    if (before[open] === "[") return starts(schema.types.map((type) => type.name), named[1], "type");
    if (before[open] === "(" && before.lastIndexOf(")") < open) return starts(schema.labels.map((label) => label.name), named[1], "label");
  }
  const property = /\b[A-Za-z_]\w*\.(\w*)$/.exec(before);
  if (property && !/\b(datetime|duration)\.\w*$/i.test(before)) return starts([...schema.names].sort(), property[1], "property");
  const key = /[{,]\s*(\w*)$/.exec(before);
  if (key && before.lastIndexOf("{") > before.lastIndexOf("}")) return starts([...schema.names].sort(), key[1], "property");
  if (word.length < 2) return null;
  const isCall = (name) => ({ name: `${name}(`, kind: "function" });
  const low = word.toLowerCase();
  const list = [
    ...KEYWORDS.filter((name) => name.toLowerCase().startsWith(low) && name.toLowerCase() !== low).map((name) => ({ name, kind: "" })),
    ...FUNCTIONS.filter((name) => name.toLowerCase().startsWith(low)).map(isCall),
  ];
  return { from: caret - word.length, list };
}

function showHints() {
  const found = suggest();
  hints = found?.list ?? [];
  if (!hints.length) return hideHints();
  hintAt = 0;
  const box = $("hints");
  box.replaceChildren(
    ...hints.map(({ name, kind }, at) => make("li", { id: `hint-${at}`, role: "option", onpointerdown: (event) => { event.preventDefault(); takeHint(at); } }, name, make("span", {}, kind))),
  );
  box.dataset.from = found.from;
  // Where the word starts, found with a mark in the painted text.
  const range = document.createRange();
  const walker = document.createTreeWalker($("paint"), NodeFilter.SHOW_TEXT);
  let left = found.from;
  while (walker.nextNode() && left > walker.currentNode.data.length) left -= walker.currentNode.data.length;
  range.setStart(walker.currentNode, left);
  const spot = range.getClientRects()[0] ?? $("paint").getBoundingClientRect();
  const frame = $("paint").getBoundingClientRect();
  box.hidden = false;
  box.style.left = `${Math.max(0, Math.min(spot.left - frame.left, frame.width - box.offsetWidth))}px`;
  box.style.top = `${spot.bottom - frame.top + 4}px`;
  markHint();
}

function markHint() {
  [...$("hints").children].forEach((item, at) => item.setAttribute("aria-selected", at === hintAt));
  $("hints").children[hintAt]?.scrollIntoView({ block: "nearest" });
  editor.setAttribute("aria-activedescendant", `hint-${hintAt}`);
}

function hideHints() {
  hints = [];
  $("hints").hidden = true;
  editor.removeAttribute("aria-activedescendant");
}

function takeHint(at) {
  const { name, kind } = hints[at];
  const text = ["label", "type", "property"].includes(kind) ? (quoted(name) ?? name) : name;
  editor.setSelectionRange(Number($("hints").dataset.from), editor.selectionStart);
  // Unlike a new value, this can be undone.
  if (!document.execCommand("insertText", false, text)) editor.setRangeText(text, editor.selectionStart, editor.selectionEnd, "end");
  hideHints();
  paint();
}

$("parameters").addEventListener("input", () => { forgetError(); paint(); });
editor.addEventListener("input", (event) => {
  forgetError();
  paint();
  if (event.inputType?.startsWith("insertText") || event.inputType?.startsWith("deleteContent")) showHints();
  else hideHints();
});
editor.addEventListener("scroll", () => { $("paint").scrollTop = editor.scrollTop; });
editor.addEventListener("blur", hideHints);
editor.addEventListener("keydown", (event) => {
  if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
    event.preventDefault();
    hideHints();
    run();
  } else if (hints.length && ["ArrowDown", "ArrowUp"].includes(event.key)) {
    event.preventDefault();
    hintAt = (hintAt + (event.key === "ArrowDown" ? 1 : hints.length - 1)) % hints.length;
    markHint();
  } else if (hints.length && ["Enter", "Tab"].includes(event.key) && !event.isComposing) {
    event.preventDefault();
    takeHint(hintAt);
  } else if (hints.length && event.key === "Escape") {
    event.preventDefault();
    hideHints();
  } else if (event.key === " " && event.ctrlKey) {
    event.preventDefault();
    showHints();
  }
});

// Running

let answer = null;
let isRunning = false;
let stopping = null;

const HINTS = {
  TimeLimit: "Add a LIMIT or start from fewer nodes. To allow more time, start dugum with --timeout.",
  RowLimit: "Add a LIMIT, or count or group instead of returning every row.",
  MemoryLimit: "Add a LIMIT, or return shorter texts and lists.",
  Parameters: "Write them as a map, such as {name: 'Ada'}.",
};

/** Runs the selected text, or the statement with the caret. */
async function run() {
  if (isRunning) return;
  const text = editor.value;
  const { selectionStart, selectionEnd } = editor;
  const part = selectionStart !== selectionEnd ? { start: selectionStart, end: selectionEnd } : statementAt(text, selectionStart);
  const query = text.slice(part.start, part.end);
  if (!query.trim()) return;
  isRunning = true;
  forgetError();
  makeRoom();
  $("run").setAttribute("aria-disabled", "true");
  const start = performance.now();
  stopping = new AbortController();
  // Most queries end before anybody could read the word.
  const offer = setTimeout(() => { $("stop").hidden = false; }, 400);
  const clock = setInterval(() => { $("status").textContent = `Running for ${Math.round((performance.now() - start) / 1000)} s`; }, 1000);
  $("status").textContent = "Running";
  const result = await ask(query, $("parameters-row").hidden ? "" : $("parameters").value, null, stopping.signal);
  clearInterval(clock);
  clearTimeout(offer);
  if (document.activeElement === $("stop")) $("run").focus();
  $("stop").hidden = true;
  isRunning = false;
  $("run").removeAttribute("aria-disabled");
  remember(query.trim(), result);
  if (result.stopped) {
    $("status").textContent = `Stopped after ${((performance.now() - start) / 1000).toFixed(1)} s${changesData(query) ? ". Nothing was changed, unless it had just finished" : ""}`;
    paint();
    if (changesData(query)) loadSchema();
    return;
  }
  if (result.error) {
    $("status").textContent = "";
    if (result.line && editor.value === text) {
      const lines = query.split("\n").slice(0, result.line - 1);
      const before = lines.reduce((sum, line) => sum + line.length + 1, 0);
      const line = [...query.split("\n")[result.line - 1]].slice(0, result.column - 1).join("");
      wrongAt = part.start + before + line.length;
    }
    paint();
    const hint = result.hint ?? HINTS[result.code];
    $("error").replaceChildren(make("p", {}, result.error), ...(hint ? [make("p", {}, hint)] : []));
    $("error").hidden = false;
    editor.setAttribute("aria-invalid", "true");
    return;
  }
  paint();
  answer = result;
  answer.known = new Map([...result.nodes.map((node) => [`n${node.id}`, node]), ...result.relationships.map((link) => [`r${link.id}`, link])]);
  const time = result.time < 10 ? result.time.toFixed(1) : Math.round(result.time).toLocaleString("en");
  const isShort = result.total > result.rows.length;
  $("status").textContent = result.columns.length
    ? `${plural(result.total, "row")} in ${time} ms${isShort ? `, the first ${result.rows.length.toLocaleString("en")} are here` : ""}`
    : `Done in ${time} ms. The query has no RETURN, so there is nothing to show.`;
  showAnswer();
  if (changesData(query)) loadSchema();
}

function showAnswer() {
  $("welcome").hidden = true;
  $("result").hidden = !answer.columns.length;
  document.body.classList.toggle("has-result", answer.columns.length > 0);
  paint();
  if (!answer.columns.length) return;
  picked.clear();
  pickedRow = null;
  sortBy = null;
  $("find").value = "";
  const hasGraph = answer.nodes.length + answer.relationships.length > 0;
  for (const button of document.querySelectorAll("[data-view]")) button.disabled = !hasGraph && button.dataset.view !== "table";
  show(hasGraph ? store.get("view", "both") : "table");
  showTable();
  showDetails();
  graph.load(answer);
}

function show(view) {
  for (const button of document.querySelectorAll("[data-view]")) button.setAttribute("aria-pressed", button.dataset.view === view);
  const wasHidden = $("graph").hidden;
  $("graph").hidden = $("graph-tools").hidden = view === "table";
  $("table").hidden = view === "graph";
  graph.resize();
  graph.center(wasHidden);
}

// What is selected, in the graph and in the table: keys such as `n1` and `r2`.

const picked = new Set();

let pickedRow = null;

/** Selects these keys, or a row with all that is in it. */
function pick(keys, row = null) {
  picked.clear();
  pickedRow = row;
  keys.forEach((key) => picked.add(key));
  for (const line of $("table").querySelectorAll("tbody tr")) line.classList.toggle("chosen", isPicked(line));
  showDetails();
  graph.draw();
  const node = keys.length === 1 && graph.nodes.get(keys[0]);
  $("say").textContent = node ? `${node.text}, ${node.node.labels.join(", ") || "no label"}, ${plural(node.degree, "relationship")} here` : "";
}

function isPicked(line) {
  if (pickedRow !== null) return Number(line.dataset.at) === pickedRow;
  return [...line.cells].some((cell) => cell.dataset.keys?.split(" ").some((key) => picked.has(key)));
}

// Table

let sortBy = null;
let shownRows = [];
const STEP = 200;

const cellKeys = (cell) => cell.slice(2);

function compare(a, b) {
  if (a[0] === "null" || b[0] === "null") return (a[0] === "null") - (b[0] === "null");
  if (a[0] === "number" && b[0] === "number") return Number(a[1]) - Number(b[1]);
  return a[1].localeCompare(b[1], "en", { numeric: true });
}

function showTable() {
  const find = $("find").value.trim().toLowerCase();
  shownRows = answer.rows.map((cells, at) => ({ cells, at }));
  if (find) shownRows = shownRows.filter(({ cells }) => cells.some((cell) => cell[1].toLowerCase().includes(find)));
  if (sortBy) {
    const { column, isDown } = sortBy;
    // Empty values stay at the end in both directions.
    shownRows.sort((a, b) => {
      const [x, y] = [a.cells[column], b.cells[column]];
      const order = compare(x, y);
      return isDown && x[0] !== "null" && y[0] !== "null" ? -order : order;
    });
  }
  const isNumber = answer.columns.map((_, column) => answer.rows.length > 0 && answer.rows.every((row) => ["number", "null"].includes(row[column][0])));
  const heads = answer.columns.map((name, column) => {
    const order = sortBy?.column === column ? (sortBy.isDown ? "descending" : "ascending") : "none";
    const mark = { none: "", ascending: " ▲", descending: " ▼" }[order];
    const sort = () => {
      sortBy = order === "none" ? { column, isDown: false } : order === "ascending" ? { column, isDown: true } : null;
      showTable();
    };
    return make("th", { scope: "col", className: isNumber[column] ? "number" : "", "aria-sort": order }, make("button", { type: "button", title: "Sort", onclick: sort }, name + mark));
  });
  const body = make("tbody");
  const end = make("p", { className: "end" });
  $("table").replaceChildren(make("table", {}, make("thead", {}, make("tr", {}, make("th"), ...heads)), body), end);
  $("table").scrollTop = 0;
  addRows();
}

/** Only rows that somebody scrolls to are made. */
function addRows() {
  const body = $("table").querySelector("tbody");
  if (!body) return;
  const from = body.rows.length;
  for (const { cells, at } of shownRows.slice(from, from + STEP)) {
    const row = make("tr");
    row.dataset.at = at;
    const keys = cells.flatMap(cellKeys);
    const number = (at + 1).toLocaleString("en");
    row.append(make("td", { className: "at" }, make("button", { type: "button", "aria-label": `Show row ${number}`, onclick: () => pick(keys, at) }, number)));
    row.append(...cells.map(makeCell));
    row.classList.toggle("chosen", isPicked(row));
    body.append(row);
  }
  const left = shownRows.length - body.rows.length;
  const missing = answer.total - answer.rows.length;
  let note = "";
  if (!shownRows.length) note = answer.rows.length ? "No row has this text." : "The query found nothing.";
  else if (!left && missing) note = `${plural(missing, "more row")} are not here. Add a LIMIT or a condition to see them.`;
  $("table").querySelector(".end").textContent = note;
}

function makeCell(cell) {
  const [kind, text] = cell;
  const keys = cellKeys(cell);
  const made = make("td", { className: kind });
  if (kind === "node" || kind === "relationship") {
    // The whole text is long, and the details show it better.
    const thing = answer.known.get(keys[0]);
    const mark = kind === "node" ? dot(mainLabel(thing)) : cord();
    made.append(make("button", { type: "button", title: text }, mark, kind === "node" ? captionOf(thing) : thing.type));
  } else {
    made.append(text);
  }
  if (keys.length) {
    made.classList.add("has");
    made.dataset.keys = keys.join(" ");
    made.onclick = () => pick(keys);
  } else {
    // A long text opens in its place, unless somebody is selecting a part of it.
    made.onclick = () => { if (getSelection().isCollapsed) made.classList.toggle("open"); };
  }
  return made;
}

$("table").addEventListener("scroll", ({ target }) => {
  if (target.scrollTop + target.clientHeight > target.scrollHeight - 600) addRows();
});
$("find").addEventListener("input", () => { showTable(); graph.draw(); });

// Colors and names of nodes

const styles = store.get("styles", {});

/** The label that decides how a node looks: the one that the fewest nodes have. */
function mainLabel(node) {
  if (!node?.labels.length) return "";
  const count = (name) => schema.labels.find((label) => label.name === name)?.count ?? Infinity;
  return node.labels.reduce((best, name) => (count(name) < count(best) ? name : best));
}

/** The place of each label in the lists of colors and shapes, so that it keeps them. */
const places = new Map(store.get("places", []));
function placeOf(label) {
  if (!places.has(label)) {
    places.set(label, places.size);
    store.set("places", [...places]);
  }
  return places.get(label);
}
function colorOfLabel(label) {
  if (styles[label]?.color) return styles[label].color;
  if (!label) return isDark() ? "#8c9aa4" : "#6b7983";
  const colors = COLORS[isDark() ? "dark" : "light"];
  return colors[placeOf(label) % colors.length];
}
const shapeOf = (label) => (label ? placeOf(label) % SHAPES.length : 0);
const colorOf = (node) => colorOfLabel(mainLabel(node));

const NAMES = ["name", "title", "label", "fullName", "username", "email", "code", "id"];
function captionOf(node) {
  const { properties } = node;
  const chosen = styles[mainLabel(node)]?.caption;
  if (chosen && properties[chosen]) return properties[chosen][1];
  const name = NAMES.find((key) => properties[key]) ?? Object.keys(properties).find((key) => properties[key][0] === "string") ?? Object.keys(properties)[0];
  return name ? properties[name][1] : mainLabel(node) || `Node ${node.id}`;
}

function restyle(label, change) {
  styles[label] = { ...styles[label], ...change };
  store.set("styles", styles);
  graph.styled();
  showSchema();
  if (answer) showTable();
}

// Graph

const canvas = $("canvas");

const FONT = getComputedStyle(document.documentElement).getPropertyValue("--ui");
/** Half the height of a card. */
const TALL = 16;

/** The place on a curved line after this part of it, from 0 to 1. */
function along([x1, y1, mx, my, x2, y2], t) {
  const u = 1 - t;
  return [u * u * x1 + 2 * u * t * mx + t * t * x2, u * u * y1 + 2 * u * t * my + t * t * y2];
}

const graph = {
  /** Everything that was loaded, by key, also what is hidden. */
  known: new Map(),
  nodes: new Map(),
  links: new Map(),
  hidden: new Set(),
  faded: new Set(),
  /** The nodes that the query returned. */
  base: new Set(),
  /** The neighbors of each expanded node. */
  opened: new Map(),
  /** The nodes whose neighbors are on their way. */
  opening: new Set(),
  view: { x: 0, y: 0, scale: 1 },
  /** The way of the nodes and of the view to new places. */
  slide: null,
  hasShown: false,
  isMoved: false,
  heat: 0,
  over: null,
  isWaiting: false,
  turn: 0,

  async load({ nodes, relationships }) {
    const turn = ++this.turn;
    for (const list of [this.known, this.nodes, this.links, this.hidden, this.faded, this.opened, this.opening]) list.clear();
    this.over = this.slide = null;
    this.hasShown = this.isMoved = false;
    this.left = Math.max(0, nodes.length - mostNodes());
    this.add(nodes.slice(0, mostNodes()), relationships);
    // A query can return relationships without the nodes at their ends.
    const missing = new Set(relationships.flatMap(({ start, end }) => [start, end]).filter((id) => !this.nodes.has(`n${id}`)));
    const room = [...missing].slice(0, mostNodes() - this.nodes.size);
    if (room.length && !this.left) {
      const more = await ask("UNWIND $nodes AS n RETURN n", "", room);
      if (turn !== this.turn) return;
      if (!more.error) this.add(more.nodes, relationships);
    }
    this.base = new Set(this.nodes.keys());
    // Mostly the other relationships are here at once, and then the graph is drawn only once.
    const connected = this.connect();
    await Promise.race([connected, new Promise((done) => setTimeout(done, 120))]);
    if (turn !== this.turn) return;
    if (!this.hasShown) this.arrange();
    await connected;
  },

  /** Adds what is not there yet. A relationship needs both of its nodes. */
  add(nodes, relationships, near = null, isExtra = false) {
    const added = [];
    for (const node of nodes) {
      const key = `n${node.id}`;
      this.known.set(key, node);
      if (this.nodes.has(key)) continue;
      // Turning by the golden angle spreads them evenly.
      const place = this.nodes.size;
      const [angle, away] = [place * 2.39996, near ? 60 + 6 * Math.sqrt(added.length) : 26 * Math.sqrt(place)];
      this.nodes.set(key, { key, node, x: (near?.x ?? 0) + Math.cos(angle) * away, y: (near?.y ?? 0) + Math.sin(angle) * away, vx: 0, vy: 0, degree: 0, pinned: false });
      added.push(key);
    }
    for (const relationship of relationships) {
      const key = `r${relationship.id}`;
      const [from, to] = [this.nodes.get(`n${relationship.start}`), this.nodes.get(`n${relationship.end}`)];
      if (!from || !to) continue;
      this.known.set(key, relationship);
      const old = this.links.get(key);
      if (old) old.isExtra &&= isExtra;
      else this.links.set(key, { key, relationship, from, to, isExtra, bend: 0 });
    }
    this.measure();
    this.count();
    return added;
  },

  get isCards() {
    return this.nodes.size <= MOST_CARDS;
  },

  /** How wide the card of each node is, which its name decides. */
  measure() {
    const pen = canvas.getContext("2d");
    pen.save();
    pen.font = `500 13px ${FONT}`;
    for (const node of this.nodes.values()) {
      const caption = captionOf(node.node).replace(/\s+/g, " ").trim() || "Empty";
      node.text = caption.length > 30 ? `${caption.slice(0, 29)}…` : caption;
      node.half = pen.measureText(node.text).width / 2 + 20;
    }
    pen.restore();
  },

  /** Which links share the same two nodes, so that they bend apart, and how many a node has. */
  count() {
    const pairs = new Map();
    for (const node of this.nodes.values()) node.degree = 0;
    for (const link of this.links.values()) {
      link.from.degree += 1;
      link.to.degree += 1;
      const pair = [link.from.key, link.to.key].sort().join();
      if (!pairs.has(pair)) pairs.set(pair, []);
      pairs.get(pair).push(link);
    }
    for (const links of pairs.values()) {
      links.forEach((link, at) => {
        const bend = (at - (links.length - 1) / 2) * 26;
        link.bend = link.from.key <= link.to.key ? bend : -bend;
        link.at = at;
      });
    }
    this.showLegend();
    this.showNote();
  },

  /** Adds the relationships between the nodes that the query did not return. */
  async connect(isNew = false) {
    const before = new Set(this.links.keys());
    for (const [key, link] of this.links) if (link.isExtra) this.links.delete(key);
    const turn = this.turn;
    if ($("connect").checked && this.nodes.size > 1) {
      const ids = [...this.nodes.keys()].map((key) => key.slice(1));
      const found = await ask("UNWIND $nodes AS a MATCH (a)-[r]->(b) WHERE b IN $nodes RETURN r", "", ids);
      if (turn !== this.turn || !$("connect").checked) return;
      if (!found.error) this.add([], found.relationships, null, true);
    }
    const isSame = before.size === this.links.size && [...this.links.keys()].every((key) => before.has(key));
    if (isSame && !isNew && this.hasShown) return;
    this.count();
    this.arrange();
  },

  async expand(key) {
    const from = this.nodes.get(key);
    if (this.opened.has(key)) return this.collapse(key);
    if (this.opening.has(key)) return;
    this.opening.add(key);
    const turn = this.turn;
    const id = [key.slice(1)];
    const query = `UNWIND $nodes AS n MATCH (n)-[r]-(m) RETURN r, m LIMIT ${mostExpanded()}`;
    const [found, all] = await Promise.all([ask(query, "", id), ask("UNWIND $nodes AS n MATCH (n)-[r]-() RETURN count(r)", "", id)]);
    if (turn !== this.turn) return;
    this.opening.delete(key);
    if (found.error) return this.showNote(found.error);
    const others = found.nodes.filter((other) => !this.nodes.has(`n${other.id}`));
    const room = Math.max(0, mostNodes() - this.nodes.size);
    this.add(others.slice(0, room), found.relationships, from);
    const near = found.nodes.map((other) => `n${other.id}`).filter((other) => this.nodes.has(other));
    if (near.length) this.opened.set(key, near);
    for (const other of found.nodes) this.hidden.delete(`n${other.id}`);
    const total = Number(all.rows?.[0]?.[0][1] ?? 0);
    await this.connect(true);
    if (others.length > room) this.showNote(`The graph shows up to ${mostNodes().toLocaleString("en")} nodes, so ${plural(others.length - room, "neighbor")} did not fit. “Query this node” shows them.`);
    else if (total > mostExpanded()) this.showNote(`${captionOf(from.node)} has ${plural(total, "relationship")}. The first ${mostExpanded()} are here.`);
    else if (!total) this.showNote(`${captionOf(from.node)} has no relationships.`);
    showDetails();
  },

  /** Takes back the neighbors, but not those that the query returned or another expanded node has. */
  collapse(key) {
    this.opened.delete(key);
    const kept = new Set([...this.base].filter((other) => this.nodes.has(other)));
    for (const other of kept) for (const near of this.opened.get(other) ?? []) if (this.nodes.has(near)) kept.add(near);
    for (const other of [...this.nodes.keys()]) if (!kept.has(other)) this.drop(other);
    this.count();
    this.arrange();
    showDetails();
  },

  drop(key) {
    this.nodes.delete(key);
    this.opened.delete(key);
    picked.delete(key);
    for (const [link, { from, to }] of this.links) if (from.key === key || to.key === key) this.links.delete(link);
  },

  hide(keys) {
    keys.forEach((key) => this.hidden.add(key));
    pick([]);
    this.count();
    this.draw();
  },

  isShown(node) {
    return !this.hidden.has(node.key);
  },

  // Layouts

  /**
   * Finds the new places first, and then all goes there in one short movement. Only a large graph
   * still settles on the screen, because finding its places takes longer than a person would wait.
   */
  arrange() {
    const [nodes, view] = [[...this.nodes.values()], this.view];
    const old = nodes.map(({ x, y }) => [x, y]);
    this.land();
    const layout = $("layout").value;
    this.targets = layout === "layers" ? this.layers() : layout === "ring" ? this.ring() : null;
    this.heat = this.targets ? 0 : 1;
    for (const [node, x, y] of this.targets ?? []) if (!node.pinned) [node.x, node.y] = [x, y];
    const end = performance.now() + 120;
    while (this.heat > 0.02 && (isCalm() || performance.now() < end)) this.step();
    const to = (!this.isMoved && this.whole()) || view;
    if (this.hasShown && !isCalm()) this.glide(to, view, nodes.map((node, at) => [node, old[at], [node.x, node.y]]));
    else this.view = to;
    this.hasShown = true;
    this.draw();
  },

  glide(to, from = this.view, nodes = []) {
    this.slide = { start: performance.now(), from, to, nodes };
    this.slideTo(0);
  },

  slideTo(part) {
    const { from, to, nodes } = this.slide;
    const between = (a, b) => a + (b - a) * part;
    for (const [node, a, b] of nodes) [node.x, node.y] = [between(a[0], b[0]), between(a[1], b[1])];
    this.view = { scale: between(from.scale, to.scale), x: between(from.x, to.x), y: between(from.y, to.y) };
  },

  /** Ends the movement at once, as soon as somebody takes hold of the graph. */
  land() {
    if (this.slide) this.slideTo(1);
    this.slide = null;
  },

  ring() {
    const nodes = [...this.nodes.values()].filter((node) => this.isShown(node));
    nodes.sort((a, b) => mainLabel(a.node).localeCompare(mainLabel(b.node)) || b.degree - a.degree);
    const size = Math.max(80, nodes.reduce((sum, node) => sum + (this.isCards ? 2 * node.half + 24 : 34), 0) / (2 * Math.PI));
    return nodes.map((node, at) => [node, size * Math.sin((at / nodes.length) * 2 * Math.PI), -size * Math.cos((at / nodes.length) * 2 * Math.PI)]);
  },

  /** Each node stands to the right of the nodes that lead to it. */
  layers() {
    const nodes = [...this.nodes.values()].filter((node) => this.isShown(node));
    const next = new Map(nodes.map((node) => [node, []]));
    const before = new Map(nodes.map((node) => [node, []]));
    for (const { from, to } of this.links.values()) {
      if (from === to || !next.has(from) || !next.has(to)) continue;
      next.get(from).push(to);
      before.get(to).push(from);
    }
    const depth = new Map();
    const starts = [...nodes].sort((a, b) => before.get(a).length - before.get(b).length || next.get(b).length - next.get(a).length);
    for (const start of starts) {
      if (depth.has(start)) continue;
      depth.set(start, 0);
      const queue = [start];
      for (const node of queue) {
        for (const other of next.get(node)) {
          if (depth.has(other)) continue;
          depth.set(other, depth.get(node) + 1);
          queue.push(other);
        }
      }
    }
    const columns = [];
    for (const node of nodes) (columns[depth.get(node)] ??= []).push(node);
    const row = new Map();
    columns.forEach((column) => column.forEach((node, at) => row.set(node, at - column.length / 2)));
    const middle = (list, node) => (list.length ? list.reduce((sum, other) => sum + row.get(other), 0) / list.length : row.get(node));
    // Standing next to their neighbours, the lines cross less.
    for (let sweep = 0; sweep < 6; sweep += 1) {
      for (const column of sweep % 2 ? [...columns].reverse() : columns) {
        const wanted = new Map(column.map((node) => [node, middle((sweep % 2 ? next : before).get(node), node)]));
        column.sort((a, b) => wanted.get(a) - wanted.get(b));
        column.forEach((node, at) => row.set(node, at - (column.length - 1) / 2));
      }
    }
    let x = 0;
    const left = columns.map((column, at) => {
      const half = this.isCards ? Math.max(...column.map((node) => node.half)) : 40;
      if (at) x += half;
      const middle = x;
      x += half + 110;
      return middle;
    });
    return nodes.map((node) => [node, left[depth.get(node)], row.get(node) * (this.isCards ? 74 : 40)]);
  },

  /** One step of the movement. Nodes push each other away and relationships pull. */
  step() {
    const nodes = [...this.nodes.values()].filter((node) => this.isShown(node));
    const { heat, isCards } = this;
    for (let i = 0; i < nodes.length; i += 1) {
      const a = nodes[i];
      a.vx -= a.x * 0.012 * heat;
      a.vy -= a.y * 0.012 * heat;
      for (let j = i + 1; j < nodes.length; j += 1) {
        const b = nodes[j];
        const [dx, dy] = [a.x - b.x || 0.1, a.y - b.y || 0.1];
        const far = dx * dx + dy * dy;
        if (far > 250000) continue;
        if (isCards) {
          // Cards that would cover each other move apart, the short way.
          const [wide, tall] = [a.half + b.half + 16 - Math.abs(dx), 2 * TALL + 22 - Math.abs(dy)];
          if (wide > 0 && tall > 0) {
            const [x, y] = tall < wide ? [0, Math.sign(dy) * tall * 0.2] : [Math.sign(dx) * wide * 0.2, 0];
            a.vx += x;
            a.vy += y;
            b.vx -= x;
            b.vy -= y;
          }
        }
        const push = ((isCards ? 4500 : 1500) * heat) / Math.max(far, 60);
        a.vx += dx * push * 0.05;
        a.vy += dy * push * 0.05;
        b.vx -= dx * push * 0.05;
        b.vy -= dy * push * 0.05;
      }
    }
    for (const { from, to } of this.links.values()) {
      if (from === to || !this.isShown(from) || !this.isShown(to)) continue;
      const [dx, dy] = [to.x - from.x, to.y - from.y];
      const far = Math.hypot(dx, dy) || 1;
      const angle = Math.atan2(dy, dx);
      // Between two cards there is room for the arrow and the name.
      const wanted = isCards ? 95 + this.reach(from, angle, true) + this.reach(to, angle, true) : 95;
      const pull = ((far - wanted) / far) * 0.35 * heat / Math.max(1, Math.sqrt(Math.min(from.degree, to.degree)));
      const share = from.degree / (from.degree + to.degree);
      from.vx += dx * pull * (1 - share);
      from.vy += dy * pull * (1 - share);
      to.vx -= dx * pull * share;
      to.vy -= dy * pull * share;
    }
    if (isCards && nodes.length * this.links.size <= 20000) this.clear(nodes);
    for (const node of nodes) {
      if (node.pinned) [node.vx, node.vy] = [0, 0];
      const speed = Math.hypot(node.vx, node.vy);
      const slow = speed > 40 ? 40 / speed : 1;
      node.x += node.vx * slow;
      node.y += node.vy * slow;
      node.vx *= 0.6;
      node.vy *= 0.6;
    }
    this.heat *= 0.985;
  },

  /** Moves cards away from lines that would go behind them. */
  clear(nodes) {
    for (const { from, to } of this.links.values()) {
      if (from === to || !this.isShown(from) || !this.isShown(to)) continue;
      const [dx, dy] = [to.x - from.x, to.y - from.y];
      const far = Math.hypot(dx, dy) || 1;
      const [ux, uy] = [-dy / far, dx / far];
      for (const node of nodes) {
        if (node === from || node === to) continue;
        const along = ((node.x - from.x) * dx + (node.y - from.y) * dy) / (far * far);
        if (along <= 0 || along >= 1) continue;
        const aside = (node.x - from.x) * ux + (node.y - from.y) * uy;
        const over = Math.abs(ux) * node.half + Math.abs(uy) * TALL + 8 - Math.abs(aside);
        if (over <= 0) continue;
        const move = Math.sign(aside || 1) * Math.min(over, 30) * 0.12;
        node.vx += ux * move;
        node.vy += uy * move;
        from.vx -= ux * move * 0.5;
        from.vy -= uy * move * 0.5;
        to.vx -= ux * move * 0.5;
        to.vy -= uy * move * 0.5;
      }
    }
  },

  // Drawing

  /** When a panel changes its width, the nodes stay where they are on the page as long as they fit. */
  resize() {
    const box = $("stage").getBoundingClientRect();
    const old = this.box;
    if (!box.width || !box.height) return;
    if (old && ["left", "top", "width", "height"].every((side) => old[side] === box[side])) return;
    [this.box, this.width, this.height] = [box, box.width, box.height];
    if (!this.hasShown) return;
    const hold = (view) => ({ scale: view.scale, x: view.x + old.left - box.left, y: view.y + old.top - box.top });
    if (!old) this.center(true);
    else {
      this.view = hold(this.view);
      if (this.slide) [this.slide.from, this.slide.to] = [hold(this.slide.from), hold(this.slide.to)];
      else this.keep();
    }
    // The new size empties the canvas, so waiting for the next picture would flicker.
    this.show();
  },

  /** The view with all nodes, and the room around them. */
  whole() {
    const nodes = [...this.nodes.values()].filter((node) => this.isShown(node));
    if (!nodes.length || !this.width) return null;
    // Around the graph is room for the names, which do not shrink with it.
    const show = (wide, tall, aside, above) => {
      const left = Math.min(...nodes.map((node) => node.x - wide(node)));
      const right = Math.max(...nodes.map((node) => node.x + wide(node)));
      const top = Math.min(...nodes.map((node) => node.y)) - tall;
      const bottom = Math.max(...nodes.map((node) => node.y)) + tall;
      const scale = Math.min(1.25, Math.max(this.width - aside, 80) / (right - left + 1), Math.max(this.height - above, 60) / (bottom - top + 1));
      const [x, y] = [this.width / 2 - ((left + right) / 2) * scale, this.height / 2 - ((top + bottom) / 2) * scale];
      return { scale, x, y, left, right, top, bottom, aside, above };
    };
    const cards = show((node) => node.half, TALL, 40, 60);
    return this.hasCards(cards.scale) ? cards : show(() => 0, 0, Math.min(150, this.width / 3), 90);
  },

  /** Moves the view only as far as needed to keep all nodes in it. */
  keep() {
    const whole = !this.isMoved && this.whole();
    if (!whole) return;
    const { scale, x, y } = this.view;
    if (scale > whole.scale) {
      this.view = whole;
      return;
    }
    const inside = (at, low, high, size, room) => Math.max(room / 2 - low * scale, Math.min(size - room / 2 - high * scale, at));
    this.view = { scale, x: inside(x, whole.left, whole.right, this.width, whole.aside), y: inside(y, whole.top, whole.bottom, this.height, whole.above) };
  },

  /** Shows all nodes in the middle, unless somebody chose another view. */
  center(isAtOnce = false) {
    if (this.isMoved || !this.hasShown) return;
    this.land();
    const whole = this.whole();
    if (!whole) return;
    if (isAtOnce || isCalm()) this.view = whole;
    else this.glide(whole);
    this.draw();
  },

  fit() {
    this.isMoved = false;
    this.center();
  },

  zoom(factor, x = this.width / 2, y = this.height / 2) {
    this.land();
    const { view } = this;
    const scale = Math.min(4, Math.max(0.05, view.scale * factor));
    view.x = x - ((x - view.x) * scale) / view.scale;
    view.y = y - ((y - view.y) * scale) / view.scale;
    view.scale = scale;
    this.isMoved = true;
    this.draw();
  },

  /** Asks for a new picture. Many changes at once make only one. */
  draw() {
    if (this.isWaiting) return;
    this.isWaiting = true;
    requestAnimationFrame(() => {
      this.isWaiting = false;
      if (this.slide) {
        const part = Math.min(1, (performance.now() - this.slide.start) / 280);
        this.slideTo(1 - (1 - part) ** 3);
        if (part === 1) {
          this.slide = null;
          this.keep();
        }
      } else if (this.heat > 0.02) {
        this.step();
        if (!this.isMoved && !this.held) this.view = this.whole() ?? this.view;
      }
      this.show();
      if (this.slide || this.heat > 0.02) this.draw();
    });
  },

  show() {
    if ($("graph").hidden || !this.width || !this.hasShown) return;
    const [wide, tall] = [Math.round(this.width * devicePixelRatio), Math.round(this.height * devicePixelRatio)];
    if (canvas.width !== wide || canvas.height !== tall) [canvas.width, canvas.height] = [wide, tall];
    const pen = canvas.getContext("2d");
    pen.setTransform(devicePixelRatio, 0, 0, devicePixelRatio, 0, 0);
    pen.clearRect(0, 0, this.width, this.height);
    this.paint(pen, this.view);
    const gap = 24 * (this.view.scale < 0.5 ? 1 : this.view.scale);
    $("stage").style.backgroundSize = `${gap}px ${gap}px`;
    $("stage").style.backgroundPosition = `${this.view.x}px ${this.view.y}px`;
  },

  radius: (node) => 9 + Math.min(9, Math.sqrt(node.degree) * 1.6),

  /** From far away, a card is too small to read, so there a node is only its shape. */
  hasCards(scale) {
    return this.isCards && scale >= 0.5;
  },

  paint(pen, view) {
    const css = getComputedStyle(document.documentElement);
    const [ink, soft, panel, wash, edge, lined, tie] = ["--ink", "--soft", "--panel", "--wash", "--edge", "--link", "--tie"].map((name) => css.getPropertyValue(name).trim());
    const { scale } = view;
    const hasCards = this.hasCards(scale);
    const find = $("find").value.trim().toLowerCase();
    const matches = (thing) => Object.values(thing.properties).some((value) => value[1].toLowerCase().includes(find)) || (thing.labels ?? [thing.type]).some((name) => name.toLowerCase().includes(find));
    const near = new Set();
    for (const { key, from, to } of this.links.values()) {
      if (picked.has(key) || picked.has(from.key) || picked.has(to.key)) [key, from.key, to.key].forEach((other) => near.add(other));
    }
    const isFaded = (node) => this.faded.has(`:${mainLabel(node.node)}`);
    const strength = (key, thing, isOff) => {
      if (isOff) return 0.12;
      if (find) return matches(thing) ? 1 : 0.15;
      return picked.size && !picked.has(key) && !near.has(key) ? 0.5 : 1;
    };
    pen.save();
    pen.translate(view.x, view.y);
    pen.scale(scale, scale);
    pen.lineCap = "round";
    pen.lineJoin = "round";
    const order = [...this.nodes.values()].filter((node) => this.isShown(node));
    const signs = [];
    for (const link of this.links.values()) {
      const { key, from, to, relationship } = link;
      if (!this.isShown(from) || !this.isShown(to)) continue;
      pen.globalAlpha = strength(key, relationship, this.faded.has(`-${relationship.type}`) || isFaded(from) || isFaded(to));
      const isChosen = picked.has(key) || this.over === key;
      const isNear = isChosen || (near.has(key) && picked.size > 0);
      const line = this.line(link, hasCards);
      pen.strokeStyle = pen.fillStyle = isNear ? tie : lined;
      // From far away, a line is still nearly as wide as a pixel.
      pen.lineWidth = Math.max(isChosen ? 3 : isNear ? 2 : 1.5, 0.7 / scale);
      pen.setLineDash(link.isExtra && scale > 0.4 ? [2, 5] : []);
      pen.stroke(line.path);
      pen.setLineDash([]);
      if (scale > 0.25) pen.fill(line.arrow);
      if (isNear || (scale > 0.6 && this.links.size <= 200)) signs.push([line, relationship.type, pen.globalAlpha, isNear]);
    }
    // The names of relationships lie on the lines, always level, so that they are easy to read.
    pen.font = `11px ${FONT}`;
    pen.textAlign = "center";
    pen.textBaseline = "middle";
    const taken = [];
    signs.sort((a, b) => b[3] - a[3]);
    const cards = hasCards ? order : [];
    for (const [line, type, alpha, isNear] of signs) {
      const half = pen.measureText(type).width / 2 + 6;
      const isFree = ([x, y]) =>
        !taken.some((box) => Math.abs(box[0] - x) < box[2] + half && Math.abs(box[1] - y) < 18) &&
        !cards.some((node) => Math.abs(node.x - x) < node.half + half && Math.abs(node.y - y) < TALL + 9);
      const spots = line.curve ? [0.5, 0.4, 0.6, 0.3, 0.7, 0.2, 0.8].map((t) => along(line.curve, t)) : [[line.x, line.y]];
      const place = spots.find(isFree);
      if (!place) continue;
      const [x, y] = place;
      taken.push([x, y, half]);
      pen.globalAlpha = alpha;
      pen.beginPath();
      pen.roundRect(x - half, y - 9, 2 * half, 18, 9);
      pen.fillStyle = isNear ? wash : panel;
      pen.fill();
      pen.fillStyle = isNear ? ink : soft;
      pen.fillText(type, x, y + 0.5);
    }
    const names = [];
    // What is selected is not covered by others.
    if (picked.size || this.over) order.sort((a, b) => (picked.has(a.key) || this.over === a.key) - (picked.has(b.key) || this.over === b.key));
    for (const node of order) {
      const isChosen = picked.has(node.key);
      const isOver = this.over === node.key;
      const label = mainLabel(node.node);
      const shape = PATHS[shapeOf(label)];
      pen.globalAlpha = strength(node.key, node.node, isFaded(node));
      if (hasCards) {
        const { x, y, half, text } = node;
        pen.beginPath();
        pen.roundRect(x - half, y - TALL, 2 * half, 2 * TALL, 10);
        // Nothing shines through a faded card.
        const alpha = pen.globalAlpha;
        pen.globalAlpha = 1;
        pen.fillStyle = panel;
        pen.fill();
        pen.globalAlpha = alpha;
        if (isChosen) {
          pen.fillStyle = wash;
          pen.fill();
        }
        pen.lineWidth = isChosen ? 2.5 : isOver ? 2 : 1.25;
        pen.strokeStyle = isChosen || isOver ? tie : edge;
        pen.stroke();
        this.stamp(pen, shape, x - half + 15, y, 6, colorOfLabel(label));
        pen.font = `500 13px ${FONT}`;
        pen.textAlign = "left";
        pen.fillStyle = ink;
        pen.fillText(text, x - half + 27, y + 0.5);
        if (node.pinned) this.stamp(pen, PATHS[0], x + half - 5, y - TALL + 5, 2.5, soft);
        continue;
      }
      const size = this.radius(node);
      // A gap in the color of the page keeps nodes apart that touch.
      if (isChosen || isOver) this.stamp(pen, shape, node.x, node.y, size + 5, tie);
      this.stamp(pen, shape, node.x, node.y, size + (isChosen || isOver ? 2.5 : 2), panel);
      this.stamp(pen, shape, node.x, node.y, size, colorOfLabel(label));
      if (pen.globalAlpha > 0.2) names.push({ node, size, weight: isChosen || isOver ? Infinity : near.has(node.key) ? 1e6 + node.degree : node.degree, alpha: pen.globalAlpha });
    }
    pen.restore();
    if (names.length) this.write(pen, view, names, ink, panel);
  },

  stamp(pen, shape, x, y, size, color) {
    pen.save();
    pen.translate(x, y);
    pen.scale(size, size);
    pen.fillStyle = color;
    pen.fill(shape);
    pen.restore();
  },

  /** Names below the shapes. They keep their size, and one that would cover another is left out. */
  write(pen, { x: left, y: top, scale }, names, ink, panel) {
    const taken = [];
    names.sort((a, b) => b.weight - a.weight);
    pen.save();
    pen.textAlign = "center";
    pen.textBaseline = "middle";
    pen.lineJoin = "round";
    pen.lineWidth = 4;
    pen.strokeStyle = panel;
    pen.fillStyle = ink;
    for (const { node, size, weight, alpha } of names.slice(0, 400)) {
      const [x, y] = [node.x * scale + left, (node.y + size) * scale + top + 11];
      pen.font = `${weight === Infinity ? 600 : 500} 12px ${FONT}`;
      const half = pen.measureText(node.text).width / 2 + 4;
      if (x + half < 0 || x - half > this.width || y < -10 || y > this.height + 10) continue;
      if (taken.some((box) => Math.abs(box[0] - x) < box[2] + half && Math.abs(box[1] - y) < 16)) continue;
      taken.push([x, y, half]);
      pen.globalAlpha = alpha;
      pen.strokeText(node.text, x, y);
      pen.fillText(node.text, x, y);
    }
    pen.restore();
  },

  /** How far the edge of a node is from its middle in this direction. */
  reach(node, angle, hasCards) {
    if (!hasCards) return this.radius(node) + 2;
    return Math.min(node.half / Math.abs(Math.cos(angle) || 1e-6), TALL / Math.abs(Math.sin(angle) || 1e-6));
  },

  /** The way of a link between the edges of its nodes, with the arrow and the middle. */
  line({ from, to, bend, at }, hasCards) {
    const path = new Path2D();
    const arrow = new Path2D();
    const tip = (x, y, angle) => {
      arrow.moveTo(x, y);
      for (const side of [2.7, -2.7]) arrow.lineTo(x + Math.cos(angle + side) * 9, y + Math.sin(angle + side) * 9);
      arrow.closePath();
    };
    if (from === to) {
      const size = this.reach(from, Math.PI / 2, hasCards);
      const loop = 13 + at * 7;
      const [x, y] = [from.x, from.y - size - loop + 4];
      path.arc(x, y, loop, 0.72 * Math.PI, 2.28 * Math.PI);
      const end = 0.28 * Math.PI;
      tip(x + Math.cos(end) * loop, y + Math.sin(end) * loop, end + 0.55 * Math.PI);
      return { path, arrow, x, y: y - loop, loop: { x, y, size: loop } };
    }
    const [dx, dy] = [to.x - from.x, to.y - from.y];
    const far = Math.hypot(dx, dy) || 1;
    const [mx, my] = [(from.x + to.x) / 2 - (dy / far) * bend * 2, (from.y + to.y) / 2 + (dx / far) * bend * 2];
    const edge = (node, gap) => {
      const angle = Math.atan2(my - node.y, mx - node.x);
      const away = Math.min(this.reach(node, angle, hasCards) + gap, far / 2);
      return [node.x + Math.cos(angle) * away, node.y + Math.sin(angle) * away, angle];
    };
    const [x1, y1] = edge(from, 1);
    const [x2, y2, angle] = edge(to, 3);
    const [x3, y3] = edge(to, 10);
    path.moveTo(x1, y1);
    path.quadraticCurveTo(mx, my, x3, y3);
    tip(x2, y2, angle + Math.PI);
    return { path, arrow, x: (x1 + 2 * mx + x2) / 4, y: (y1 + 2 * my + y2) / 4, curve: [x1, y1, mx, my, x2, y2] };
  },

  /** What is at a place on the canvas: a node, else a link. */
  at(px, py) {
    const { x: left, y: top, scale } = this.view;
    const [x, y] = [(px - left) / scale, (py - top) / scale];
    const hasCards = this.hasCards(scale);
    let found = null;
    let least = 6 / scale;
    for (const node of this.nodes.values()) {
      if (!this.isShown(node)) continue;
      const [dx, dy] = [Math.abs(node.x - x), Math.abs(node.y - y)];
      const far = hasCards ? Math.max(dx - node.half, dy - TALL) : Math.hypot(dx, dy) - this.radius(node);
      if (far < least) [least, found] = [far, node.key];
    }
    if (found) return found;
    least = 7 / scale;
    for (const link of this.links.values()) {
      if (!this.isShown(link.from) || !this.isShown(link.to)) continue;
      const { curve, loop } = this.line(link, hasCards);
      let far = Infinity;
      if (loop) far = Math.abs(Math.hypot(loop.x - x, loop.y - y) - loop.size);
      else {
        for (let i = 0; i <= 16; i += 1) {
          const [atX, atY] = along(curve, i / 16);
          far = Math.min(far, Math.hypot(atX - x, atY - y) - 3);
        }
      }
      if (far < least) [least, found] = [far, link.key];
    }
    return found;
  },

  /** The nearest node in a direction, for the arrow keys. */
  next(key, dx, dy) {
    const shown = [...this.nodes.values()].filter((node) => this.isShown(node));
    const from = this.nodes.get(key);
    if (!from) return shown.sort((a, b) => b.degree - a.degree)[0]?.key;
    let [best, least] = [key, Infinity];
    for (const node of shown) {
      const [x, y] = [node.x - from.x, node.y - from.y];
      const ahead = x * dx + y * dy;
      const aside = Math.abs(x * dy - y * dx);
      if (node !== from && ahead > 0 && aside <= ahead * 1.5 && ahead + aside * 2 < least) [best, least] = [node.key, ahead + aside * 2];
    }
    return best;
  },

  /** Moves the view if a node is not in it. */
  reveal(key) {
    this.land();
    const node = this.nodes.get(key);
    const [x, y] = [node.x * this.view.scale + this.view.x, node.y * this.view.scale + this.view.y];
    if (x > 40 && x < this.width - 40 && y > 30 && y < this.height - 30) return;
    this.view.x += this.width / 2 - x;
    this.view.y += this.height / 2 - y;
    this.isMoved = true;
  },

  styled() {
    this.measure();
    this.showLegend();
    this.draw();
  },

  showLegend() {
    const [labels, types] = [new Map(), new Map()];
    const plus = (map, key) => map.set(key, (map.get(key) ?? 0) + 1);
    for (const node of this.nodes.values()) if (this.isShown(node)) plus(labels, mainLabel(node.node));
    for (const { relationship, from, to } of this.links.values()) if (this.isShown(from) && this.isShown(to)) plus(types, relationship.type);
    const toggle = (name) => () => {
      if (!this.faded.delete(name)) this.faded.add(name);
      this.styled();
    };
    const entry = (name, text, count, mark) => make("div", { className: "entry" }, mark,
      make("button", { type: "button", "aria-pressed": !this.faded.has(name), title: "Fade or show", onclick: toggle(name) }, make("span", { className: "name" }, text), make("span", { className: "count" }, count.toLocaleString("en"))));
    const byCount = (map) => [...map].sort((a, b) => b[1] - a[1]);
    $("legend").replaceChildren(
      ...byCount(labels).map(([label, count]) => entry(`:${label}`, label || "No label", count, make("button", { type: "button", title: "Change color and caption", "aria-label": `Change color and caption of ${label || "nodes without a label"}`, onclick: ({ currentTarget }) => styleMenu(currentTarget, label) }, dot(label)))),
      ...byCount(types).map(([type, count]) => entry(`-${type}`, type, count, cord())),
    );
  },

  showNote(text = "") {
    const parts = [text];
    if (!text && this.left) parts.push(`${plural(this.left, "more node")} are only in the table.`);
    if (!text && this.hidden.size) parts.push(`${plural(this.hidden.size, "node")} hidden.`);
    const note = parts.filter(Boolean).join(" ");
    $("graph-note").replaceChildren(note);
    if (!text && this.hidden.size) {
      const back = () => { this.hidden.clear(); this.isMoved = false; this.count(); this.arrange(); };
      $("graph-note").append(" ", make("button", { type: "button", onclick: back }, "Show again"));
    }
    $("graph-note").hidden = !note;
  },
};

/** Where the pointer is on the canvas. */
function spot(event) {
  const frame = canvas.getBoundingClientRect();
  return [event.clientX - frame.left, event.clientY - frame.top];
}

const fingers = new Map();
let start = null;
let last = { time: -Infinity };

canvas.addEventListener("pointerdown", (event) => {
  hideMenu();
  if (event.button !== 0) return;
  canvas.setPointerCapture(event.pointerId);
  graph.land();
  const [x, y] = spot(event);
  fingers.set(event.pointerId, [x, y]);
  // The first click can open or close the details, and then the graph moves. The second click of a
  // double click still means what was under the first one.
  const near = event.pointerType === "mouse" ? 5 : 25;
  const isSecond = event.timeStamp - last.time < 500 && Math.hypot(event.clientX - last.x, event.clientY - last.y) < near;
  const key = isSecond ? last.key : graph.at(x, y);
  last = { time: event.timeStamp, x: event.clientX, y: event.clientY, key };
  start = { x, y, key, hasMoved: false, view: { ...graph.view } };
  graph.held = graph.nodes.get(key) ?? null;
});

canvas.addEventListener("pointermove", (event) => {
  const [x, y] = spot(event);
  if (fingers.size === 2 && fingers.has(event.pointerId)) {
    const [, other] = [...fingers].find(([id]) => id !== event.pointerId);
    const old = fingers.get(event.pointerId);
    const far = (point) => Math.hypot(point[0] - other[0], point[1] - other[1]) || 1;
    graph.zoom(far([x, y]) / far(old), (x + other[0]) / 2, (y + other[1]) / 2);
    fingers.set(event.pointerId, [x, y]);
    start = null;
    return;
  }
  if (!start) {
    const over = graph.at(x, y);
    if (over !== graph.over) {
      graph.over = over;
      canvas.style.cursor = over ? "pointer" : "grab";
      graph.draw();
    }
    return;
  }
  if (!start.hasMoved && Math.hypot(x - start.x, y - start.y) < 4) return;
  start.hasMoved = true;
  if (graph.held) {
    const { view, held } = graph;
    [held.x, held.y, held.pinned] = [(x - view.x) / view.scale, (y - view.y) / view.scale, true];
    if (!graph.targets) graph.heat = Math.max(graph.heat, 0.3);
  } else {
    graph.view.x = start.view.x + x - start.x;
    graph.view.y = start.view.y + y - start.y;
  }
  graph.isMoved = true;
  graph.draw();
});

for (const name of ["pointerup", "pointercancel"]) {
  canvas.addEventListener(name, (event) => {
    fingers.delete(event.pointerId);
    if (start && !start.hasMoved && name === "pointerup") {
      const { key } = start;
      if (!key) pick([]);
      else if (event.shiftKey) pick(picked.has(key) ? [...picked].filter((other) => other !== key) : [...picked, key]);
      else pick([key]);
    }
    start = null;
    graph.held = null;
  });
}

canvas.addEventListener("dblclick", () => {
  last.time = -Infinity;
  if (graph.nodes.has(last.key)) graph.expand(last.key);
});
canvas.addEventListener("wheel", (event) => {
  event.preventDefault();
  // A pinch on a touchpad arrives as a wheel with Ctrl and small steps.
  graph.zoom(Math.exp(-event.deltaY * (event.ctrlKey ? 0.01 : 0.0018)), ...spot(event));
}, { passive: false });
canvas.addEventListener("keydown", (event) => {
  const way = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] }[event.key];
  const chosen = [...picked].filter((key) => graph.nodes.has(key));
  if (way && event.shiftKey) {
    event.preventDefault();
    graph.land();
    [graph.view.x, graph.view.y, graph.isMoved] = [graph.view.x - way[0] * 60, graph.view.y - way[1] * 60, true];
    graph.draw();
  } else if (way) {
    event.preventDefault();
    const key = graph.next(chosen.at(-1), ...way);
    if (!key) return;
    pick([key]);
    graph.reveal(key);
  } else if (event.key === "Enter" && chosen.length) {
    event.preventDefault();
    graph.expand(chosen[0]);
  } else if (event.key === "+" || event.key === "=") graph.zoom(1.25);
  else if (event.key === "-") graph.zoom(0.8);
  else if (event.key === "0") graph.fit();
  else if (event.key === "Escape") pick([]);
  else if (["Delete", "Backspace"].includes(event.key) && picked.size) graph.hide([...picked].filter((key) => key[0] === "n"));
});

// Menus on the graph

function openMenu(x, y, ...items) {
  const menu = $("menu");
  menu.replaceChildren(...items);
  menu.hidden = false;
  menu.style.left = `${Math.max(4, Math.min(x, graph.width - menu.offsetWidth - 4))}px`;
  menu.style.top = `${Math.max(4, Math.min(y, graph.height - menu.offsetHeight - 4))}px`;
  menu.querySelector("button, input, select")?.focus();
}

const hideMenu = () => { $("menu").hidden = true; };

/** What can be done with a node, for the menu and for the details. */
function acts(key) {
  const node = graph.nodes.get(key);
  if (!node) return [];
  const isOpen = graph.opened.has(key);
  const list = [
    [isOpen ? "Collapse" : "Expand", () => graph.expand(key)],
    ["Hide", () => graph.hide([key])],
    ["Show only neighbors", () => showOnlyNear(key)],
    ["Query this node", () => { setQuery(`MATCH (n)-[r]-(m)\nWHERE id(n) = ${key.slice(1)}\nRETURN n, r, m`); editor.focus(); }],
  ];
  if (node.pinned) list.push(["Let it move", () => { node.pinned = false; graph.arrange(); }]);
  return list;
}

function showOnlyNear(key) {
  const near = new Set([key]);
  for (const { from, to } of graph.links.values()) {
    if (from.key === key) near.add(to.key);
    if (to.key === key) near.add(from.key);
  }
  graph.hide([...graph.nodes.keys()].filter((other) => !near.has(other)));
  graph.isMoved = false;
  graph.arrange();
  pick([key]);
}

canvas.addEventListener("contextmenu", (event) => {
  let [x, y] = spot(event);
  let key = graph.at(x, y);
  if (event.button !== 2 && picked.size === 1 && document.activeElement === canvas) {
    // The key for menus is about the selected node, wherever the pointer is.
    [key] = picked;
    const node = graph.nodes.get(key);
    if (node) [x, y] = [node.x * graph.view.scale + graph.view.x, node.y * graph.view.scale + graph.view.y];
  }
  if (!graph.nodes.has(key)) return;
  event.preventDefault();
  pick([key]);
  openMenu(x, y, ...acts(key).map(([text, act]) => make("button", { type: "button", role: "menuitem", onclick: () => { hideMenu(); act(); } }, text)));
});

function styleMenu(from, label) {
  const frame = $("stage").getBoundingClientRect();
  const names = new Set();
  for (const { node } of graph.nodes.values()) if (mainLabel(node) === label) Object.keys(node.properties).forEach((name) => names.add(name));
  const color = make("input", { type: "color", value: colorOfLabel(label), oninput: ({ target }) => restyle(label, { color: target.value }) });
  const caption = make("select", { onchange: ({ target }) => restyle(label, { caption: target.value }) }, make("option", { value: "" }, "Automatic"), ...[...names].sort().map((name) => make("option", { value: name, selected: styles[label]?.caption === name }, name)));
  openMenu(from.getBoundingClientRect().left - frame.left, 0, make("label", {}, "Color", color), make("label", {}, "Caption", caption));
}

document.addEventListener("pointerdown", (event) => {
  if (!$("menu").contains(event.target) && event.target !== canvas) hideMenu();
});
/** The arrow keys go through a menu, and Escape leaves it. */
function walkMenu(menu, leave) {
  menu.addEventListener("keydown", (event) => {
    const items = [...menu.querySelectorAll("[role=menuitem]:not([hidden])")];
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    if (step && items.length) {
      event.preventDefault();
      items[(items.indexOf(document.activeElement) + step + items.length) % items.length].focus();
    }
    if (event.key === "Escape") leave();
  });
}
walkMenu($("menu"), () => { hideMenu(); canvas.focus(); });

// Details

function showDetails() {
  const box = $("details");
  const keys = [...picked];
  const things = keys.map((key) => [key, graph.known.get(key) ?? answer.known.get(key)]).filter(([, thing]) => thing);
  const wasHidden = box.hidden;
  box.hidden = !things.length && pickedRow === null;
  if (box.hidden !== wasHidden) graph.resize();
  if (box.hidden) return;
  const close = make("button", { type: "button", className: "close", "aria-label": "Close details", onclick: () => pick([]) }, "×");
  if (pickedRow !== null) {
    const row = answer.rows[pickedRow];
    const cells = answer.columns.flatMap((name, column) => [make("dt", {}, name), make("dd", {}, ...(cellKeys(row[column]).length ? [make("button", { type: "button", onclick: () => pick(cellKeys(row[column])) }, row[column][1])] : [row[column][1]]))]);
    box.replaceChildren(close, make("h2", {}, `Row ${(pickedRow + 1).toLocaleString("en")}`), make("dl", {}, ...cells));
    return;
  }
  if (things.length > 1) {
    const list = things.slice(0, 100).map(([key, thing]) => make("dd", {}, make("button", { type: "button", onclick: () => pick([key]) }, key[0] === "n" ? captionOf(thing) : thing.type)));
    const nodes = keys.filter((key) => key[0] === "n");
    box.replaceChildren(close, make("h2", {}, `${things.length} selected`), make("div", { className: "acts" }, make("button", { type: "button", onclick: () => graph.hide(nodes) }, "Hide")), make("dl", {}, ...list));
    return;
  }
  const [[key, thing]] = things;
  const isNode = key[0] === "n";
  const mark = isNode ? dot(mainLabel(thing)) : cord();
  const name = (id) => {
    const node = graph.known.get(`n${id}`);
    return make("button", { type: "button", onclick: () => pick([`n${id}`]) }, node ? captionOf(node) : `Node ${id}`);
  };
  const properties = Object.entries(thing.properties).flatMap(([title, value]) => [make("dt", {}, title), make("dd", {}, value[1])]);
  box.replaceChildren(
    close,
    make("h2", {}, mark, isNode ? thing.labels.join(", ") || "No label" : thing.type),
    make("p", {}, `id ${thing.id}`),
    make("div", { className: "acts" }, ...(isNode ? acts(key).map(([text, act]) => make("button", { type: "button", onclick: act }, text)) : [name(thing.start), "to", name(thing.end)])),
    properties.length ? make("dl", {}, ...properties) : make("p", {}, "It has no properties."),
  );
}

// Export

function save(name, content) {
  const link = make("a", { href: URL.createObjectURL(content), download: name });
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 10000);
}

function csv(separator) {
  const field = (text) => (/["\n\r]/.test(text) || text.includes(separator) ? `"${text.replaceAll('"', '""')}"` : text);
  const lines = [answer.columns, ...shownRows.map(({ cells }) => cells.map(([kind, text]) => (kind === "null" ? "" : text)))];
  return lines.map((line) => line.map(field).join(separator)).join("\n");
}

/** Numbers are copied digit by digit, as JavaScript cannot hold all of them. */
function json() {
  const value = ([kind, text]) => (["null", "boolean"].includes(kind) || (kind === "number" && /^-?\d+(\.\d+)?(e[+-]?\d+)?$/i.test(text)) ? text : JSON.stringify(text));
  const map = (entries) => `{${entries.map(([name, text]) => `${JSON.stringify(name)}: ${text}`).join(", ")}}`;
  const whole = (cell) => {
    if (!["node", "relationship"].includes(cell[0])) return value(cell);
    const { labels, type, start, end, id, properties } = answer.known.get(cell[2]);
    const inside = ["properties", map(Object.entries(properties).map(([name, property]) => [name, value(property)]))];
    return map([["id", id], ...(labels ? [["labels", JSON.stringify(labels)]] : [["type", JSON.stringify(type)], ["start", start], ["end", end]]), inside]);
  };
  return `[\n${shownRows.map(({ cells }) => `  ${map(cells.map((cell, column) => [answer.columns[column], whole(cell)]))}`).join(",\n")}\n]\n`;
}

function png() {
  const [old, width, height, isMoved] = [graph.view, graph.width, graph.height, graph.isMoved];
  if (!width) return;
  const picture = make("canvas", { width: width * 3, height: height * 3 });
  const pen = picture.getContext("2d");
  pen.scale(3, 3);
  pen.fillStyle = getComputedStyle(document.documentElement).getPropertyValue("--panel");
  pen.fillRect(0, 0, width, height);
  graph.paint(pen, old);
  [graph.view, graph.isMoved] = [old, isMoved];
  picture.toBlob((blob) => save("graph.png", blob));
}

async function exportAs(kind) {
  if (kind === "csv") save("result.csv", new Blob([csv(",")], { type: "text/csv" }));
  if (kind === "json") save("result.json", new Blob([json()], { type: "application/json" }));
  if (kind === "png") png();
  if (kind === "copy") {
    try {
      await navigator.clipboard.writeText(csv("\t"));
      $("status").textContent = `Copied ${plural(shownRows.length, "row")}`;
    } catch {
      $("status").textContent = "The browser did not allow copying. Export the table instead.";
    }
  }
}

function openExport(isOpen) {
  $("export-menu").hidden = !isOpen;
  $("export").setAttribute("aria-expanded", isOpen);
  document.querySelector("[data-export=png]").hidden = !graph.nodes.size || $("graph").hidden;
  if (isOpen) $("export-menu").querySelector("button").focus();
}
$("export").addEventListener("click", () => openExport($("export-menu").hidden));
for (const item of document.querySelectorAll("[data-export]")) {
  item.addEventListener("click", () => {
    openExport(false);
    $("export").focus();
    exportAs(item.dataset.export);
  });
}
document.addEventListener("pointerdown", ({ target }) => { if (!target.closest(".export")) openExport(false); });
walkMenu($("export-menu"), () => { openExport(false); $("export").focus(); });

// Widths of the panels

const SIZES = {
  "size-side": { least: 200, most: 480, step: 16, unit: "px", at: (x) => x - $("side").getBoundingClientRect().left },
  "size-graph": {
    least: 20, most: 80, step: 2, unit: "",
    at: (x) => {
      const [left, right] = [$("graph").getBoundingClientRect().left, $("table").getBoundingClientRect().right];
      return ((x - left) / (right - left)) * 100;
    },
  },
  "size-details": { least: 220, most: 640, step: 16, unit: "px", at: (x) => $("details").getBoundingClientRect().right - x },
};
for (const grip of document.querySelectorAll(".grip")) {
  const name = grip.dataset.size;
  const { least, most, step, unit, at } = SIZES[name];
  const root = document.documentElement;
  const usual = parseFloat(getComputedStyle(root).getPropertyValue(`--${name}`));
  let size = usual;
  const change = (wanted) => {
    size = Math.round(Math.min(most, Math.max(least, wanted)));
    root.style.setProperty(`--${name}`, size + unit);
    grip.setAttribute("aria-valuenow", size);
  };
  // Only when the width is settled, the graph goes to the middle again.
  const settle = () => {
    store.set(name, size);
    graph.resize();
    graph.center();
  };
  grip.setAttribute("aria-valuemin", least);
  grip.setAttribute("aria-valuemax", most);
  change(store.get(name, usual));
  grip.addEventListener("pointerdown", (event) => {
    if (event.button !== 0) return;
    // Else the browser selects text while dragging.
    event.preventDefault();
    grip.setPointerCapture(event.pointerId);
    grip.classList.add("held");
  });
  grip.addEventListener("pointermove", (event) => { if (grip.classList.contains("held")) change(at(event.clientX)); });
  for (const end of ["pointerup", "pointercancel"]) grip.addEventListener(end, () => { grip.classList.remove("held"); settle(); });
  grip.addEventListener("dblclick", () => { change(usual); settle(); });
  grip.addEventListener("keydown", (event) => {
    // The details are to the right of their line, so they grow to the left.
    const way = name === "size-details" ? -step : step;
    const wanted = { ArrowLeft: size - way, ArrowRight: size + way, Home: least, End: most, Enter: usual }[event.key];
    if (wanted === undefined) return;
    event.preventDefault();
    change(wanted);
    settle();
  });
}

// Sidebar: what is in the database

let schemaTurn = 0;

async function loadSchema() {
  const turn = ++schemaTurn;
  const old = new Map([...schema.labels, ...schema.types].map((item) => [item.name, item]));
  const kinds = (rows) => rows.map(([name, count]) => ({ name: name[1], count: Number(count[1]), names: old.get(name[1])?.names ?? [], isOpen: old.get(name[1])?.isOpen }));
  const draw = () => {
    showSchema();
    graph.styled();
    if (!answer) showWelcome();
  };
  // A large graph takes a while to count, so what is there first does not wait for the rest.
  let isSlow = false;
  const load = async (part, query, read, none) => {
    const { rows, error } = await ask(query);
    if (turn !== schemaTurn) return;
    if (!error) schema[part] = read(rows);
    if (!error && part === "types") schema.links = schema.types.reduce((sum, item) => sum + item.count, 0);
    schema.notes[part] = error ? `Could not count them: ${error}.` : none;
    if (isSlow) draw();
  };
  const all = Promise.all([
    load("labels", "MATCH (n) UNWIND labels(n) AS label RETURN label, count(*) AS count ORDER BY count DESC, label", kinds, "No node has a label yet."),
    load("types", "MATCH ()-[r]->() RETURN type(r) AS type, count(*) AS count ORDER BY count DESC, type", kinds, "There are none yet."),
    load("indexes", "SHOW INDEXES", (rows) => rows.map((row) => row.map((cell) => cell[1]))),
    load("nodes", "MATCH (n) RETURN count(n)", (rows) => Number(rows[0][0][1])),
  ]);
  await Promise.race([all, new Promise((done) => setTimeout(done, 150))]);
  if (turn !== schemaTurn) return;
  isSlow = true;
  draw();
  await all;
  if (turn !== schemaTurn) return;
  // The names of properties come from a few nodes of each kind, so that this stays quick.
  const names = async (item, pattern) => {
    const found = await ask(`MATCH ${pattern} WITH x LIMIT 200 UNWIND keys(x) AS name RETURN DISTINCT name ORDER BY name`);
    item.names = (found.rows ?? []).map((row) => row[0][1]);
  };
  const ends = async (item, pattern) => {
    const found = await ask(`MATCH (a)${pattern}(b) WITH a, b LIMIT 200 RETURN DISTINCT labels(a)[0], labels(b)[0] LIMIT 6`);
    item.ends = (found.rows ?? []).map((row) => row.map((cell) => (cell[0] === "null" ? null : cell[1])));
  };
  const jobs = [];
  for (const item of schema.labels.slice(0, 60)) if (quoted(item.name)) jobs.push(() => names(item, `(x:${quoted(item.name)})`));
  for (const item of schema.types.slice(0, 60)) {
    if (!quoted(item.name)) continue;
    jobs.push(() => names(item, `()-[x:${quoted(item.name)}]->()`), () => ends(item, `-[:${quoted(item.name)}]->`));
  }
  await Promise.all([1, 2, 3, 4].map(async () => { while (jobs.length && turn === schemaTurn) await jobs.shift()(); }));
  if (turn !== schemaTurn) return;
  schema.names = new Set([...schema.labels, ...schema.types].flatMap((item) => item.names));
  showSchema();
}

function showSchema() {
  const start = (query) => () => { setQuery(query); run(); };
  const end = (label) => make("span", { className: "end" }, dot(label), label ?? "No label");
  const list = (items, isLabel) => make("ul", {}, ...items.map((item) => {
    const name = quoted(item.name);
    const mark = isLabel ? dot(item.name) : cord();
    const query = isLabel ? `MATCH (n:${name})\nRETURN n\nLIMIT ${setting("rows")}` : `MATCH (a)-[r:${name}]->(b)\nRETURN a, r, b\nLIMIT ${setting("rows")}`;
    const more = make("ul", { className: "more", hidden: !item.isOpen },
      ...(item.ends ?? []).map(([from, to]) => make("li", {}, end(from), cord(), make("span", { className: "only-heard" }, "to"), end(to))),
      ...(item.names.length ? item.names : ["No properties"]).map((property) => make("li", {}, property)));
    const go = make("button", { type: "button", className: "go", title: `Show up to ${setting("rows")} of them`, disabled: !name, onclick: start(query) }, mark, make("span", { className: "label" }, item.name), make("span", { className: "count" }, item.count.toLocaleString("en")));
    const open = make("button", { type: "button", className: "open", "aria-expanded": Boolean(item.isOpen), "aria-label": `Properties of ${item.name}` });
    open.addEventListener("click", () => {
      item.isOpen = !item.isOpen;
      more.hidden = !item.isOpen;
      open.setAttribute("aria-expanded", item.isOpen);
    });
    return make("li", { className: "kind" }, make("div", { className: "row" }, open, go), more);
  }));
  const parts = [];
  parts.push(make("h2", {}, "Labels"), schema.labels.length ? list(schema.labels, true) : make("p", {}, schema.notes.labels));
  parts.push(make("h2", {}, "Relationships"), schema.types.length ? list(schema.types, false) : make("p", {}, schema.notes.types));
  if (schema.indexes.length) parts.push(make("h2", {}, "Indexes"), make("ul", { className: "indexes" }, ...schema.indexes.map(([label, property, unique]) => make("li", {}, dot(label), make("span", { className: "label" }, `${label}.${property}`), unique === "true" ? make("span", { className: "count" }, "unique") : ""))));
  const total = (count, name, mark) => {
    const word = plural(count, name);
    return make("span", { title: word }, mark, make("b", {}, count.toLocaleString("en", { notation: "compact" })), make("span", { className: "word" }, word.slice(word.indexOf(" "))));
  };
  const totals = [];
  if (schema.nodes !== null) totals.push(total(schema.nodes, "node", dot(null)));
  if (schema.links !== null) totals.push(total(schema.links, "relationship", cord()));
  $("totals").replaceChildren(...totals);
  $("data").replaceChildren(...parts);
}

// Sidebar: queries from before

let past = store.get("history", []);
/** The query that was removed last, until another one runs. */
let removed = null;

function changePast(entries) {
  past = entries;
  store.set("history", past);
  showHistory();
}

function forget(entry, button) {
  const at = [...document.querySelectorAll(".remove")].indexOf(button);
  removed = entry;
  changePast(past.filter((other) => other !== entry));
  // The button is gone, so the keyboard goes on with the next one.
  const left = document.querySelectorAll(".remove");
  (left[Math.min(at, left.length - 1)] ?? $("undo")).focus();
}

function remember(query, result) {
  if (setting("history") === "off") return;
  const old = past.find((entry) => entry.query === query);
  past = [{ query, when: Date.now(), kept: old?.kept ?? false, failed: Boolean(result.error), rows: result.total ?? 0 }, ...past.filter((entry) => entry !== old)];
  let left = 200;
  removed = null;
  changePast(past.filter((entry) => entry.kept || left-- > 0));
}

function showHistory() {
  const find = $("history-find").value.trim().toLowerCase();
  const found = past.filter((entry) => entry.query.toLowerCase().includes(find)).sort((a, b) => b.when - a.when);
  const today = new Date().setHours(0, 0, 0, 0);
  const day = ({ kept, when }) => (kept ? "Starred" : when >= today ? "Today" : when >= today - 86400000 ? "Yesterday" : "Earlier");
  const row = (entry) => {
    const what = `${entry.failed ? "Failed" : plural(entry.rows, "row")}, ${new Date(entry.when).toLocaleString([], { dateStyle: "medium", timeStyle: "short" })}`;
    const old = make("button", { type: "button", className: "old", title: `${entry.query}\n\n${what}`, onclick: () => { setQuery(entry.query); editor.focus(); } }, make("code", {}, entry.query.replace(/\s+/g, " ")), entry.failed ? make("span", { className: "bad" }, "failed") : "");
    const keep = make("button", { type: "button", className: "keep", "aria-pressed": entry.kept, "aria-label": "Star this query", title: entry.kept ? "Remove the star" : "Keep at the top", onclick: () => { entry.kept = !entry.kept; changePast(past); } }, entry.kept ? "★" : "☆");
    const remove = make("button", { type: "button", className: "remove", "aria-label": "Remove this query", title: "Remove", onclick: ({ currentTarget }) => forget(entry, currentTarget) }, "×");
    return make("li", { className: "row" }, old, keep, remove);
  };
  const parts = ["Starred", "Today", "Yesterday", "Earlier"].flatMap((name) => {
    const entries = found.filter((entry) => day(entry) === name);
    return entries.length ? [make("h2", {}, name), make("ul", {}, ...entries.map(row))] : [];
  });
  $("history-list").replaceChildren(...(parts.length ? parts : [make("p", {}, past.length ? "No query has this text." : "Queries that you run are kept here, in this browser.")]));
  $("removed").hidden = !removed;
}

// Start

const EXAMPLE = `CREATE (ada:Person {name: 'Ada Lovelace', born: 1815}),
       (charles:Person {name: 'Charles Babbage', born: 1791}),
       (mary:Person {name: 'Mary Somerville', born: 1780}),
       (engine:Machine {name: 'Analytical Engine', designed: 1837}),
       (london:City {name: 'London'}),
       (ada)-[:KNOWS {since: date('1833-06-05')}]->(charles),
       (mary)-[:TAUGHT]->(ada),
       (mary)-[:KNOWS]->(charles),
       (charles)-[:DESIGNED]->(engine),
       (ada)-[:WROTE_ABOUT {year: 1843}]->(engine),
       (ada)-[:BORN_IN]->(london),
       (charles)-[:BORN_IN]->(london)
RETURN *`;

function showWelcome() {
  const item = (title, query, act) => make("li", {}, make("button", { type: "button", onclick: act ?? (() => { setQuery(query); run(); }) }, title, make("code", {}, query.length > 90 ? `${query.slice(0, 88)}…` : query)));
  const isEmpty = schema.nodes === 0;
  const [label, type] = [schema.labels.find(({ name }) => quoted(name)), schema.types.find(({ name }) => quoted(name))];
  const items = [];
  if (isEmpty) items.push(item("Put a small example into the editor", EXAMPLE, () => { setQuery(EXAMPLE); editor.focus(); }));
  if (type) items.push(item("See how things are connected", "MATCH (a)-[r]->(b) RETURN a, r, b LIMIT 100"));
  if (label) items.push(item(`Look at ${label.name}`, `MATCH (n:${quoted(label.name)}) RETURN n LIMIT 25`));
  if (type) items.push(item("Find the nodes with the most relationships", "MATCH (n)-[r]-() RETURN n, count(r) AS relationships ORDER BY relationships DESC LIMIT 20"));
  const key = (text) => make("kbd", {}, text);
  $("welcome").replaceChildren(
    make("h2", {}, isEmpty ? "This database is empty" : "What do you want to know?"),
    make("p", {}, isEmpty ? "Write a CREATE query, or start with an example. Nothing changes before you run it." : "Write a query above, pick a label on the left, or start with one of these."),
    make("ul", {}, ...items),
    make("p", {}, key(RUN_KEY), " runs the selected text or the query with the caret. ", key("Double-click"), " a node to bring its neighbors and again to take them back. ", key("Right-click"), " it for more. With the keyboard, use the arrow keys, ", key("Return"), " and the menu key in the graph."),
  );
}

$("run").addEventListener("click", run);
$("stop").addEventListener("click", () => stopping.abort());
$("run-key").textContent = RUN_KEY;
$("parameters").addEventListener("keydown", (event) => { if (event.key === "Enter") run(); });
for (const button of document.querySelectorAll("[data-view]")) button.addEventListener("click", () => { store.set("view", button.dataset.view); show(button.dataset.view); });
$("layout").addEventListener("change", () => { graph.isMoved = false; for (const node of graph.nodes.values()) node.pinned = false; graph.arrange(); });
$("connect").addEventListener("change", () => graph.connect());
$("zoom-in").addEventListener("click", () => graph.zoom(1.3));
$("zoom-out").addEventListener("click", () => graph.zoom(1 / 1.3));
$("fit").addEventListener("click", () => graph.fit());
$("history-find").addEventListener("input", showHistory);
$("undo").addEventListener("click", () => {
  const entry = removed;
  removed = null;
  changePast([...past, entry]);
  $("history-find").focus();
});
// On a narrow page, the sidebar lies over the query and its result.
const narrow = matchMedia("(max-width: 760px)");
function openSide(isOpen) {
  $("side").hidden = !isOpen;
  $("toggle-side").setAttribute("aria-expanded", isOpen);
  document.querySelector("main").inert = isOpen && narrow.matches;
  graph.resize();
  graph.center();
}
const makeRoom = () => { if (narrow.matches) openSide(false); };
const leaveSide = () => { openSide(false); $("toggle-side").focus(); };
$("toggle-side").addEventListener("click", () => {
  openSide($("side").hidden);
  if (narrow.matches) document.querySelector(".side [aria-selected=true]").focus();
});
$("shade").addEventListener("click", leaveSide);
$("side").addEventListener("keydown", (event) => { if (event.key === "Escape" && narrow.matches) leaveSide(); });
narrow.addEventListener("change", () => openSide(!narrow.matches));
makeRoom();
const sideTabs = [...document.querySelectorAll(".side [role=tab]")];
for (const tab of sideTabs) {
  tab.addEventListener("keydown", (event) => {
    const step = { ArrowRight: 1, ArrowLeft: -1 }[event.key];
    if (!step) return;
    const next = sideTabs[(sideTabs.indexOf(tab) + step + sideTabs.length) % sideTabs.length];
    next.focus();
    next.click();
  });
  tab.addEventListener("click", () => {
    for (const other of sideTabs) {
      other.setAttribute("aria-selected", other === tab);
      other.tabIndex = other === tab ? 0 : -1;
      $(other.getAttribute("aria-controls")).hidden = other !== tab;
    }
  });
}
new ResizeObserver(() => graph.resize()).observe($("stage"));
addEventListener("resize", () => { graph.resize(); graph.center(true); });
function changeTheme() {
  showTheme();
  showSchema();
  graph.styled();
  if (answer) showTable();
}
systemDark.addEventListener("change", changeTheme);
$("theme").addEventListener("click", () => {
  const wanted = isDark() ? "light" : "dark";
  // Back at the theme of the system, the page follows it again.
  $("set-theme").value = wanted === (systemDark.matches ? "dark" : "light") ? "system" : wanted;
  changeSettings(["theme"]);
});

function showSettings() {
  document.documentElement.style.setProperty("--query-size", `${setting("text")}px`);
  document.documentElement.dataset.motion = setting("motion");
}

function changeSettings(names) {
  store.set("settings", Object.fromEntries(fields.map((field) => [field.dataset.setting, field.value])));
  showSettings();
  if (names.includes("theme")) changeTheme();
  if (names.includes("rows")) showSchema();
  if (names.includes("text")) paint();
  if (names.includes("nodes") && answer) graph.load(answer);
}

const settings = $("settings");
/** The first click on this button only asks. */
function askToClear(isAsking) {
  const button = $("clear-history");
  button.classList.toggle("sure", isAsking);
  button.disabled = !past.length;
  button.textContent = isAsking ? `Remove ${past.length === 1 ? "it" : `all ${past.length}`}?` : "Clear history";
}
for (const field of fields) field.addEventListener("change", () => changeSettings([field.dataset.setting]));
$("open-settings").addEventListener("click", () => {
  askToClear(false);
  settings.showModal();
});
$("close-settings").addEventListener("click", () => settings.close());
// Around the dialog is its own backdrop.
settings.addEventListener("click", (event) => { if (event.target === settings) settings.close(); });
$("clear-history").addEventListener("click", ({ currentTarget }) => {
  if (!currentTarget.classList.contains("sure")) return askToClear(true);
  removed = null;
  changePast([]);
  askToClear(false);
  $("close-settings").focus();
});
$("clear-history").addEventListener("blur", () => askToClear(false));
$("reset-settings").addEventListener("click", () => {
  const changed = fields.filter((field) => {
    const usual = [...field.options].find((option) => option.defaultSelected).value;
    const isOther = field.value !== usual;
    field.value = usual;
    return isOther;
  });
  changeSettings(changed.map((field) => field.dataset.setting));
});
showSettings();

paint();
showHistory();
showSchema();
showWelcome();
loadSchema();
editor.focus();
