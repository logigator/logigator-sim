// The async / background-run surface: runAsync (bounded + interruptible),
// the coherent in-run snapshot handoff, delta snapshots, and the liveness guarantee that
// getStatus / snapshot stay responsive during an *unbounded* run.
//
// Every async test is bounded (finite `ticks`, or an explicit `stop()` then `await`) so the suite
// can never hang on a runaway run.

import test from "node:test";
import assert from "node:assert/strict";
import { setTimeout as sleep } from "node:timers/promises";

import { Simulation } from "../index.js";

// inA → NOT → link1 ; inB → NOT → link3 — small, well-defined change sets.
const BOARD = {
  components: [
    { type: 200, outputs: [0] },
    { type: 1, inputs: [0], outputs: [1] },
    { type: 200, outputs: [2] },
    { type: 1, inputs: [2], outputs: [3] },
  ],
};

// `n` rings of three NOT gates: every link flips every tick, so a tick's cost grows with `n`.
function rings(n) {
  return {
    components: Array.from({ length: 3 * n }, (_, i) => ({
      type: 1,
      inputs: [i],
      outputs: [i % 3 === 2 ? i - 2 : i + 1],
    })),
  };
}

test("on a heavy board, a timed run() and an in-run snapshot come within a few hundred ticks", async () => {
  // A run that read the clock or drained commands only every few thousand ticks would hold either
  // up for a second or more here. Counted in ticks, since a stalled machine stretches the time.
  const sim = new Simulation(rings(12000));
  try {
    sim.run({ ms: 5 });
    const ran = sim.getStatus().tick;
    assert.ok(ran < 500, `run({ ms: 5 }) ran ${ran} ticks`);

    const run = sim.runAsync({});
    try {
      const gaps = [];
      let last = (await sim.snapshot(false, 0)).tick;
      for (let i = 0; i < 5; i++) {
        const { tick } = await sim.snapshot(false, 0);
        gaps.push(tick - last);
        last = tick;
      }
      assert.ok(Math.min(...gaps) < 500, `ticks between snapshots: ${gaps}`);
    } finally {
      sim.stop();
      await run;
    }
  } finally {
    sim.destroy();
  }
});

// A simulation whose every tick takes at least `ms`, whatever the machine and build profile.
function withSlowTicks(ms) {
  for (let n = 15000; ; n *= 2) {
    const sim = new Simulation(rings(n));
    let fastest = Infinity;
    for (let i = 0; i < 5; i++) {
      const t = performance.now();
      sim.tick();
      fastest = Math.min(fastest, performance.now() - t);
    }
    if (fastest >= ms) return sim;
    sim.destroy();
  }
}

test("batch lengths vary on a slow board", async () => {
  // Batches of one constant length would show a signal whose period divides it in the same phase
  // at every boundary. A tick here outlasts the 1 ms batch, so a batch is one tick plus the extra
  // one that about every other batch gets. A boundary missed on a busy machine only makes a step
  // look longer.
  const sim = withSlowTicks(2);
  try {
    const ticks = new Set();
    const run = sim.runAsync({});
    try {
      while (ticks.size < 21) ticks.add((await sim.snapshot(true, 0)).tick);
    } finally {
      sim.stop();
      await run;
    }
    const steps = [...ticks].map((t, i, all) => t - all[i - 1]).slice(1);
    const long = steps.filter((s) => s > 1).length;
    assert.ok(long >= 5, `ticks between boundaries: ${steps}`);
  } finally {
    sim.destroy();
  }
});

test("bounded runAsync resolves and reports the final tick", async () => {
  const sim = new Simulation(BOARD);
  try {
    await sim.runAsync({ ticks: 1000 });
    const s = sim.getStatus();
    assert.equal(s.running, false);
    assert.equal(s.tick, 1000);
  } finally {
    sim.destroy();
  }
});

test("unbounded runAsync stays live: getStatus is non-blocking, stop() resolves it", async () => {
  const sim = new Simulation(BOARD);
  try {
    const run = sim.runAsync({}); // unbounded
    assert.equal(sim.getStatus().running, true, "running as soon as runAsync() returns");
    // getStatus must return promptly while the sim ticks in the background (lock-free atomics).
    const t0 = Date.now();
    let sawRunning = false;
    for (let i = 0; i < 5; i++) {
      if (sim.getStatus().running) sawRunning = true;
      await new Promise((r) => setTimeout(r, 5));
    }
    assert.ok(Date.now() - t0 < 1000, "polling getStatus during a run must not block");
    assert.ok(sawRunning, "an unbounded run reports Running");
    sim.stop();
    await run; // resolves at the next batch boundary
    assert.equal(sim.getStatus().running, false);
  } finally {
    sim.destroy();
  }
});

test("stop() straight after runAsync() ends the run, even before the worker picks it up", async () => {
  // No round trip between the two calls, so the worker often dequeues the run after the stop. A
  // lost stop would leave the run going forever; the unref'd timer turns that into a failure, and
  // destroy() still ends the run so the process can exit.
  for (let i = 0; i < 200; i++) {
    const sim = new Simulation(BOARD);
    try {
      const run = sim.runAsync({});
      sim.stop();
      const outcome = await Promise.race([
        run.then(() => "stopped"),
        sleep(2000, "still running", { ref: false }),
      ]);
      assert.equal(outcome, "stopped", `attempt ${i}`);
    } finally {
      sim.destroy();
    }
  }
});

test("stop() then runAsync() restarts: the old run ends, the new one is accepted", async () => {
  const sim = new Simulation(BOARD);
  try {
    for (let i = 0; i < 200; i++) {
      const old = sim.runAsync({});
      await sleep(Math.random() * 2);
      sim.stop();
      const next = sim.runAsync({ ticks: 10 });
      await old;
      await next; // rejects if the worker still saw the stopped run as in progress
      assert.equal(sim.getStatus().running, false, `attempt ${i}`);
    }
  } finally {
    sim.destroy();
  }
});

test("a refused second runAsync still leaves running false once the first ends", async () => {
  const sim = new Simulation(BOARD);
  try {
    const run = sim.runAsync({});
    await assert.rejects(sim.runAsync({ ticks: 10 }), /already in progress/);
    assert.equal(sim.getStatus().running, true);
    sim.stop();
    await run;
    assert.equal(sim.getStatus().running, false);
  } finally {
    sim.destroy();
  }
});

test("a snapshot during an unbounded run has the links of its tick", async () => {
  // A NOT reading its own output: link 0 flips every tick, so its value follows from the tick.
  const board = { components: [{ type: 1, inputs: [0], outputs: [0] }] };
  const byParity = [];
  const stepped = new Simulation(board);
  try {
    for (let i = 0; i < 2; i++) {
      stepped.tick();
      byParity[stepped.getStatus().tick % 2] = stepped.link(0);
    }
  } finally {
    stepped.destroy();
  }
  assert.notEqual(byParity[0], byParity[1]);

  const sim = new Simulation(board);
  try {
    const run = sim.runAsync({});
    try {
      for (let i = 0; i < 50; i++) {
        const snap = await sim.snapshot(false, 0);
        assert.equal(snap.isDelta, false);
        assert.equal(snap.links.length, 1);
        assert.equal((snap.links[0] & 1) === 1, byParity[snap.tick % 2], `tick ${snap.tick}`);
      }
    } finally {
      sim.stop();
      await run;
    }
  } finally {
    sim.destroy();
  }
});

test("Full then Delta: a small post-baseline change is a coherent delta", async () => {
  const sim = new Simulation(BOARD);
  try {
    sim.run({ ticks: 5 });

    // First delta request returns the Full baseline.
    const base = await sim.snapshot(true, 1.0);
    assert.equal(base.isDelta, false, "first snapshot is the Full baseline");

    // Drive A high; after settling exactly links 0 (inA) and 1 (NOT A) have flipped.
    sim.submitInput([{ comp: 0, frames: [{ state: [true] }] }]);
    sim.run({ ticks: 5 });

    const d = await sim.snapshot(true, 1.0);
    assert.equal(d.isDelta, true, "a small post-baseline change set is a Delta");
    const ids = d.ids;
    assert.ok(ids instanceof Uint32Array);
    assert.deepEqual([...ids].sort(), [0, 1], "exactly the links that flipped");
    for (let i = 0; i < ids.length; i++) {
      const bit = ((d.values[i >> 3] >> (i & 7)) & 1) === 1;
      assert.equal(bit, sim.link(ids[i]), `delta value for link ${ids[i]}`);
    }
  } finally {
    sim.destroy();
  }
});

test("run() rejects an unbounded blocking run", () => {
  const sim = new Simulation(BOARD);
  try {
    assert.throws(() => sim.run({}), /finite/);
    // Bounds too large to represent lower to unbounded; `ms: Infinity` used to panic instead.
    assert.throws(() => sim.run({ ms: Infinity }), /finite/);
    assert.throws(() => sim.run({ ticks: Infinity }), /finite/);
  } finally {
    sim.destroy();
  }
});
