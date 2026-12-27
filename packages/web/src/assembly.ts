// Complete-frame assembly: a frame is the set of stripe updates sharing an id; frames
// are presented whole and in arrival order, at most `max` waiting at once.

export interface Closable {
	close(): void;
}

export interface Part<P extends Closable> {
	i: number;
	y: number;
	pic: P;
}

interface Pending<P extends Closable> {
	parts: number;
	/** The stripes that came, decoded or not, and how many of the others never will. */
	came: Set<number>;
	lost: number;
	need: number;
	got: Part<P>[];
	t0: number;
}

export class FrameQueue<P extends Closable> {
	private readonly frames = new Map<number, Pending<P>>();
	private readonly order: number[] = [];
	private newest: number | null = null;
	private cutoff: number | null = null;
	/** The frame each stripe's picture on screen is from. */
	private shown = new Map<number, number>();
	/** The frame each stripe's last keyframe is from. */
	private keys = new Map<number, number>();

	constructor(private readonly max: number) {}

	get size(): number {
		return this.order.length;
	}

	has(id: number): boolean {
		return this.frames.has(id);
	}

	/** Notes a stripe update of frame `id`; false when that frame began before the last cut. */
	seen(id: number): boolean {
		if (this.newest === null || ((id - this.newest) | 0) > 0) this.newest = id;
		return this.cutoff === null || ((id - this.cutoff) | 0) >= 0;
	}

	/** A reset mid-stream: drops what waits, and the remaining stripes of every frame
	 * begun so far, which could never complete. Returns the newest frame id seen. */
	cut(): number | null {
		this.clear();
		if (this.newest !== null) this.cutoff = (this.newest + 1) >>> 0;
		return this.newest;
	}

	/** Registers frame `id` on its first stripe update; false when the queue is full. */
	open(id: number, parts: number, now: number): boolean {
		if (this.frames.has(id)) return true;
		if (this.order.length >= this.max) return false;
		this.frames.set(id, {
			parts,
			came: new Set(),
			lost: 0,
			need: parts,
			got: [],
			t0: now,
		});
		this.order.push(id);
		return true;
	}

	/** Stripe `i` of frame `id` came, on a screen of `stripes`. A keyframe replaces what its
	 * stripe still had under way, so an older frame no longer waits for that and is presented
	 * with the stripes it has. */
	came(id: number, i: number, key: boolean, stripes: number) {
		this.frames.get(id)?.came.add(i);
		if (key) this.keys.set(i, id);
		for (const [n, f] of this.frames) {
			let coming = 0;
			for (let s = 0; s < stripes; s++) {
				const k = this.keys.get(s);
				const replaced = k !== undefined && ((n - k) | 0) < 0;
				if (!f.came.has(s) && !replaced) coming++;
			}
			f.lost = Math.max(0, f.parts - f.came.size - coming);
		}
	}

	/** One of the frame's stripes will not come (dropped, or nothing decoded). */
	skip(id: number) {
		const f = this.frames.get(id);
		if (f) f.need--;
	}

	/** A decoded stripe; false (and the picture is the caller's) when its frame is gone. */
	add(id: number, part: Part<P>): boolean {
		const f = this.frames.get(id);
		if (!f) return false;
		f.got.push(part);
		return true;
	}

	/** Presents every complete frame at the head of the queue, in the order they began. With a
	 * stream per stripe that isn't always their own order: what is older than the picture its
	 * stripe already shows is left out. */
	flush(present: (id: number, parts: Part<P>[], t0: number) => void) {
		while (this.order.length) {
			const id = this.order[0];
			const f = this.frames.get(id)!;
			if (f.got.length < f.need - f.lost) return;
			this.order.shift();
			this.frames.delete(id);
			const parts = f.got.filter((g) => {
				const top = this.shown.get(g.i);
				if (top !== undefined && ((id - top) | 0) < 0) {
					g.pic.close();
					return false;
				}
				this.shown.set(g.i, id);
				return true;
			});
			present(id, parts, f.t0);
		}
	}

	clear() {
		for (const f of this.frames.values()) for (const g of f.got) g.pic.close();
		this.frames.clear();
		this.order.length = 0;
	}

	/** A new stream: frame ids start over. */
	reset() {
		this.clear();
		this.shown.clear();
		this.keys.clear();
		this.newest = null;
		this.cutoff = null;
	}
}

const LATE_MAX = 3;

/** Asks for keyframes at most every `ms`. One asked for too early goes out once it may, unless
 * the keyframe came first: on a still screen no later frame would bring the question up again.
 * After `LATE_MAX` of those with no picture shown it leaves it to later frames, so a decoder
 * that fails on every keyframe doesn't ask for ever. */
export class KeyRequests {
	private last = -Infinity;
	private timer: ReturnType<typeof setTimeout> | undefined;
	private late = 0;

	constructor(
		private readonly send: () => void,
		private readonly ms = 500
	) {}

	ask() {
		const left = this.last + this.ms - performance.now();
		if (left > 0) {
			if (this.late >= LATE_MAX) return;
			this.timer ??= setTimeout(() => {
				this.timer = undefined;
				this.late++;
				this.last = -Infinity;
				this.ask();
			}, left);
			return;
		}
		this.done();
		this.last = performance.now();
		this.send();
	}

	/** A picture was shown: decoding works. */
	shown() {
		this.late = 0;
	}

	/** A new stream: nothing asked for before counts. */
	reset() {
		this.done();
		this.late = 0;
		this.last = -Infinity;
	}

	/** The keyframe came, or none is needed any more. */
	done() {
		clearTimeout(this.timer);
		this.timer = undefined;
	}
}

/** p50/p95 of the samples since the last take. */
export class Percentiles {
	private sorted: number[] = [];
	add(ms: number) {
		const s = this.sorted;
		if (s.length >= 10000) return;
		let lo = 0;
		let hi = s.length;
		while (lo < hi) {
			const mid = (lo + hi) >> 1;
			if (s[mid] <= ms) lo = mid + 1;
			else hi = mid;
		}
		s.splice(lo, 0, ms);
	}
	take(): { p50: number; p95: number } {
		const s = this.sorted;
		this.sorted = [];
		const at = (q: number) =>
			s.length ? s[Math.min(s.length - 1, Math.ceil(q * s.length) - 1)] : 0;
		return { p50: at(0.5), p95: at(0.95) };
	}
}
