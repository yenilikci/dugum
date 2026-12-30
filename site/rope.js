// Two ropes tied in a reef knot. The ropes are simulated, so pulling them really tightens the
// knot, and it holds because they cannot pass through each other.

const RADIUS = 0.1;
const STEP = 0.075; // Between two points of a rope. Less than the radius, so ropes cannot cross.
const REACH = 3.4; // Where the simulated part ends. From there the ropes go on straight.
const SIDES = 14;
const FINE = 3; // Drawn rings for each simulated point.

// One rope: from the left, around the loop of the other one, and back to the left.
function bight() {
  const shape = [
    [-REACH, 0.3, 0], [-2.2, 0.3, 0], [-1.35, 0.3, 0.1], [-0.92, 0.29, 0.16], [-0.45, 0.36, 0.02],
    [0, 0.47, -0.15], [0.42, 0.56, 0.02], [0.78, 0.46, 0.15], [0.98, 0.22, 0.17], [1.03, 0, 0.17],
  ];
  const back = shape.slice(0, -1).reverse().map(([x, y, z]) => [x, -y, z]);
  const line = [...shape, ...back], fine = [];
  for (let i = 0; i < line.length - 1; i++)
    for (let t = 0; t < 1; t += 0.02) fine.push(curve(line, i, t));
  fine.push(line.at(-1));
  const points = [fine[0]];
  let left = STEP;
  for (let i = 1; i < fine.length; i++) {
    let from = fine[i - 1], far = Math.hypot(...fine[i].map((v, k) => v - from[k]));
    while (far >= left) {
      from = from.map((v, k) => v + ((fine[i][k] - v) * left) / far);
      points.push(from);
      far -= left;
      left = STEP;
    }
    left -= far;
  }
  return points;
}

function curve(points, i, t) {
  const at = (k) => points[Math.max(0, Math.min(points.length - 1, k))];
  const [a, b, c, d] = [at(i - 1), at(i), at(i + 1), at(i + 2)];
  return b.map((_, k) => 0.5 * (2 * b[k] + (c[k] - a[k]) * t + (2 * a[k] - 5 * b[k] + 4 * c[k] - d[k]) * t * t
    + (3 * b[k] - a[k] - 3 * c[k] + d[k]) * t * t * t));
}

export class Ropes {
  constructor() {
    const one = bight();
    this.count = one.length;
    // The other rope is the same, turned half around the vertical axis.
    const all = [...one, ...one.map(([x, y, z]) => [-x, y, -z])];
    this.now = Float32Array.from(all.flat());
    this.before = this.now.slice();
    this.pull = 0; // How far the four ends are pulled outwards.
    this.want = 0;
    this.held = null; // The point that somebody holds, and where to.
    this.moved = 1;
    this.rest = null; // Where the points go when the ends are let go.
  }

  step() {
    const { now, before, count } = this, total = count * 2;
    this.pull += Math.max(-0.02, Math.min(0.02, (this.want - this.pull) * 0.08));
    let moved = 0;
    for (let i = 0; i < total * 3; i++) {
      const speed = Math.max(-0.03, Math.min(0.03, (now[i] - before[i]) * 0.9));
      before[i] = now[i];
      now[i] += speed + (i % 3 === 2 ? -now[i] * 0.002 : 0);
      moved = Math.max(moved, Math.abs(speed));
    }
    // Pushing on a rope only crumples it, so a loose knot comes back by itself.
    if (this.rest && !this.held && this.want < 0.3)
      for (let i = 0; i < total * 3; i++) {
        const back = Math.max(-0.02, Math.min(0.02, (this.rest[i] - now[i]) * 0.05));
        now[i] += back;
        before[i] += back;
        moved = Math.max(moved, Math.abs(back));
      }
    if (this.held) {
      const { point, x, y } = this.held;
      for (let k = -3; k <= 3; k++) {
        const i = point + k;
        if (i < 0 || i >= total || Math.floor(i / count) !== Math.floor(point / count)) continue;
        const share = 0.12 * (1 - Math.abs(k) / 4);
        now[i * 3] += Math.max(-0.04, Math.min(0.04, (x - now[i * 3]) * share));
        now[i * 3 + 1] += Math.max(-0.04, Math.min(0.04, (y - now[i * 3 + 1]) * share));
      }
    }
    for (let round = 0; round < 14; round++) {
      for (let rope = 0; rope < 2; rope++) {
        const from = rope * count, to = from + count - 1;
        for (let i = from; i < to; i++) this.apart(i, i + 1, STEP, 1, true);
        // Rope does not like to bend: every fourth point stays away.
        for (let i = from; i < to - 3; i++) this.apart(i, i + 4, STEP * 3.55, 0.35, false);
        this.pin(from, rope ? 1 : -1, 0.3);
        this.pin(to, rope ? 1 : -1, -0.3);
      }
      this.collide(round % 4 === 0);
    }
    this.moved = Math.max(moved, Math.abs(this.want - this.pull) > 0.002 ? 1 : 0);
  }

  pin(i, side, y) {
    this.now[i * 3] = side * (REACH + this.pull);
    this.now[i * 3 + 1] = y;
    this.now[i * 3 + 2] = 0;
  }

  apart(a, b, far, share, both) {
    const { now } = this, i = a * 3, j = b * 3;
    const x = now[j] - now[i], y = now[j + 1] - now[i + 1], z = now[j + 2] - now[i + 2];
    const length = Math.hypot(x, y, z) || 1e-6;
    if (!both && length >= far) return;
    const move = ((length - far) / length) * 0.5 * share;
    now[i] += x * move; now[i + 1] += y * move; now[i + 2] += z * move;
    now[j] -= x * move; now[j + 1] -= y * move; now[j + 2] -= z * move;
  }

  collide(search) {
    const { now, count } = this, total = count * 2, near = RADIUS * 2;
    if (search) {
      this.pairs = [];
      const wide = (near + 0.06) ** 2;
      for (let a = 0; a < total; a++) {
        const x = now[a * 3], y = now[a * 3 + 1], z = now[a * 3 + 2];
        for (let b = a + 1; b < total; b++) {
          if (b - a < 6 && Math.floor(a / count) === Math.floor(b / count)) continue;
          const u = now[b * 3] - x, v = now[b * 3 + 1] - y, w = now[b * 3 + 2] - z;
          if (u * u + v * v + w * w < wide) this.pairs.push(a, b);
        }
      }
    }
    for (let k = 0; k < this.pairs.length; k += 2) this.apart(this.pairs[k], this.pairs[k + 1], near, 0.9, false);
  }

  // How much longer than it should be the rope is: more than a little means the knot is tight.
  strain() {
    const { now, count } = this;
    let length = 0;
    for (let i = 0; i < count - 1; i++)
      length += Math.hypot(now[i * 3 + 3] - now[i * 3], now[i * 3 + 4] - now[i * 3 + 1], now[i * 3 + 5] - now[i * 3 + 2]);
    return length / (STEP * (count - 1)) - 1;
  }
}

const VERTEX = `#version 300 es
in vec3 at; in vec3 normal; in vec3 along; in vec4 skin;
uniform vec2 scale;
out vec3 n; out vec3 t; out vec4 s;
void main() {
  n = normal; t = along; s = skin;
  float near = 1.0 / (1.0 - at.z * 0.1);
  gl_Position = vec4(at.xy * scale * near, -at.z * 0.3, 1.0);
}`;

// The sheath of a climbing rope: strands that run around it both ways, over and under each other.
const FRAGMENT = `#version 300 es
precision highp float;
in vec3 n; in vec3 t; in vec4 s;
uniform vec3 main_[2]; uniform vec3 mark[2]; uniform vec3 shade[2];
out vec4 color;
void main() {
  int rope = s.w > 0.5 ? 1 : 0;
  float around = s.y * 9.0, forth = s.x * 11.0;
  float a = around + forth, b = around - forth;
  vec2 cell = vec2(floor(a), floor(b)), in_ = vec2(fract(a), fract(b)) - 0.5;
  bool over = mod(cell.x + cell.y, 2.0) < 1.0;
  float across = over ? in_.x : in_.y;
  float ends = over ? in_.y : in_.x;
  float height = (1.0 - 4.0 * across * across) * (1.0 - 1.6 * ends * ends);
  float strand = over ? mod(cell.x, 9.0) : mod(cell.y + 4.0, 9.0);
  vec3 cloth = strand < 1.0 ? mark[rope] : main_[rope];
  vec3 side = normalize(cross(n, t));
  vec3 bump = normalize(n + (over ? side + t * 0.6 : side - t * 0.6) * across * -0.75);
  vec3 sun = normalize(vec3(-0.45, 0.8, 0.75));
  float light = max(dot(bump, sun), 0.0);
  float sky = 0.5 + 0.5 * bump.y;
  float shine = pow(max(dot(reflect(-sun, bump), vec3(0.0, 0.0, 1.0)), 0.0), 18.0) * 0.16;
  float open = s.z * mix(0.62, 1.0, smoothstep(0.0, 0.55, height));
  vec3 lit = mix(shade[rope], cloth, clamp((light * 0.85 + sky * 0.34) * open, 0.0, 1.0));
  color = vec4(lit + shine * open, 1.0);
}`;

export function draw(canvas, ropes, colors) {
  const gl = canvas.getContext("webgl2", { antialias: true, alpha: true, premultipliedAlpha: true });
  if (!gl) return null;
  const program = gl.createProgram();
  for (const [kind, text] of [[gl.VERTEX_SHADER, VERTEX], [gl.FRAGMENT_SHADER, FRAGMENT]]) {
    const shader = gl.createShader(kind);
    gl.shaderSource(shader, text);
    gl.compileShader(shader);
    gl.attachShader(program, shader);
  }
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) return null;
  gl.useProgram(program);
  gl.enable(gl.DEPTH_TEST);

  // A ring at each end more, far outside, for the straight part of the rope.
  const { count } = ropes, rings = (count - 1) * FINE + 3, size = 13;
  const data = new Float32Array(2 * rings * (SIDES + 1) * size);
  const index = [];
  for (let rope = 0; rope < 2; rope++)
    for (let r = 0; r < rings - 1; r++)
      for (let k = 0; k < SIDES; k++) {
        const a = (rope * rings + r) * (SIDES + 1) + k, b = a + SIDES + 1;
        index.push(a, b, a + 1, a + 1, b, b + 1);
      }
  gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, gl.createBuffer());
  gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint32Array(index), gl.STATIC_DRAW);
  gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
  gl.bufferData(gl.ARRAY_BUFFER, data.byteLength, gl.DYNAMIC_DRAW);
  [["at", 3], ["normal", 3], ["along", 3], ["skin", 4]].reduce((from, [name, n]) => {
    const place = gl.getAttribLocation(program, name);
    gl.enableVertexAttribArray(place);
    gl.vertexAttribPointer(place, n, gl.FLOAT, false, size * 4, from * 4);
    return from + n;
  }, 0);
  const set = (name, value) => gl.uniform3fv(gl.getUniformLocation(program, name), value.flat());
  set("main_", colors.map((c) => c.main));
  set("mark", colors.map((c) => c.mark));
  set("shade", colors.map((c) => c.shade));
  const scale = gl.getUniformLocation(program, "scale");
  const shadows = new Float32Array(count * 2 * SIDES);

  function build() {
    const { now } = ropes;
    let out = 0;
    for (let rope = 0; rope < 2; rope++) {
      const first = rope * count, line = [];
      for (let i = first; i < first + count; i++) line.push([now[i * 3], now[i * 3 + 1], now[i * 3 + 2]]);
      const side = rope ? 1 : -1, path = [[side * 30, line[0][1], 0]];
      for (let i = 0; i < count - 1; i++) for (let f = 0; f < FINE; f++) path.push(curve(line, i, f / FINE));
      path.push(line[count - 1], [side * 30, line[count - 1][1], 0]);
      // The frame moves along without turning around the rope.
      let up = [0, 0, 1];
      const frames = path.map((at, r) => {
        const a = path[Math.max(0, r - 1)], b = path[Math.min(rings - 1, r + 1)];
        const t = unit([b[0] - a[0], b[1] - a[1], b[2] - a[2]]);
        const d = dot(up, t);
        up = unit([up[0] - t[0] * d, up[1] - t[1] * d, up[2] - t[2] * d]);
        return { at, t, up, w: cross(t, up) };
      });
      occlude(rope, frames);
      frames.forEach(({ at, t, up: u, w }, r) => {
        const place = Math.max(0, Math.min((count - 1) * FINE, r - 1)) / FINE;
        const long = r === 0 ? -Math.abs(30 - REACH - ropes.pull) : r === rings - 1 ? place * STEP + 30 - REACH - ropes.pull : place * STEP;
        const low = Math.floor(place), high = Math.min(count - 1, low + 1), part = place - low;
        for (let k = 0; k <= SIDES; k++) {
          const angle = (k / SIDES) * Math.PI * 2, c = Math.cos(angle), s = Math.sin(angle), m = k % SIDES;
          const n = [u[0] * c + w[0] * s, u[1] * c + w[1] * s, u[2] * c + w[2] * s];
          const open = shadows[(first + low) * SIDES + m] * (1 - part) + shadows[(first + high) * SIDES + m] * part;
          data.set([at[0] + n[0] * RADIUS, at[1] + n[1] * RADIUS, at[2] + n[2] * RADIUS, ...n, ...t,
            long / (RADIUS * 6.283) * 1.0, k / SIDES, open, rope], out);
          out += size;
        }
      });
    }
  }

  // How much of the light the other parts of the ropes leave for each side of each point.
  function occlude(rope, frames) {
    const { now } = ropes, total = count * 2;
    for (let i = 0; i < count; i++) {
      const { at, up, w } = frames[1 + i * FINE], me = rope * count + i, near = [];
      for (let j = 0; j < total; j++) {
        if (Math.abs(j - me) < 6 && Math.floor(j / count) === rope) continue;
        const x = now[j * 3] - at[0], y = now[j * 3 + 1] - at[1], z = now[j * 3 + 2] - at[2], far = Math.hypot(x, y, z);
        if (far < 0.62) near.push([x / far, y / far, z / far, (1 - far / 0.62) ** 2]);
      }
      for (let k = 0; k < SIDES; k++) {
        const angle = (k / SIDES) * Math.PI * 2, c = Math.cos(angle), s = Math.sin(angle);
        const n = [up[0] * c + w[0] * s, up[1] * c + w[1] * s, up[2] * c + w[2] * s];
        let dark = 0;
        for (const [x, y, z, much] of near) dark += Math.max(0, n[0] * x + n[1] * y + n[2] * z) * much;
        shadows[me * SIDES + k] = 1 / (1 + dark * 0.85);
      }
    }
  }

  return (unitX, unitY) => {
    build();
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
    gl.uniform2f(scale, unitX, unitY);
    gl.bufferSubData(gl.ARRAY_BUFFER, 0, data);
    gl.drawElements(gl.TRIANGLES, index.length, gl.UNSIGNED_INT, 0);
  };
}

const dot = (a, b) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
const cross = (a, b) => [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
const unit = (a) => { const l = Math.hypot(...a) || 1; return [a[0] / l, a[1] / l, a[2] / l]; };
