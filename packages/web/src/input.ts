// The way of the viewer's input to the server: the WebSocket. While a QUIC session is open,
// short messages also go in its datagrams, so that a packet lost on the way doesn't hold back
// the keys behind it. The server applies whichever copy comes first, each once and in order
// (crates/starfold-server/src/input_order.rs has the format).
//
// Of the pointer's positions and the acknowledgements only the newest counts, and there may be
// more than a hundred a second. While a session is open, each goes in a datagram, and only
// some on the WebSocket.

/** The pauses after which the datagram copies go out again. */
const AGAIN_MS = [10, 20, 40];
/** A longer message goes on the WebSocket alone. */
const SHORT = 200;
/** The WebSocket gets the newest position and acknowledgement this often, and the last one. */
export const THIN_MS = 100;
/** Keys, buttons, scroll steps and the clipboard: each counts, once and in order. */
const NUMBERED = new Set(['k', 'r', 'b', 's', 'sp', 'c']);

/** Messages of which only the newest counts: the first goes at once, then one per THIN_MS. */
class Newest {
	private waiting = '';
	private timer: ReturnType<typeof setTimeout> | undefined;

	constructor(private readonly ws: (s: string) => void) {}

	give(s: string) {
		this.waiting = s;
		if (this.timer === undefined) this.pass();
	}

	/** What waits goes now, or not at all. */
	settle(send = true) {
		if (send && this.waiting) this.ws(this.waiting);
		this.waiting = '';
	}

	private pass() {
		this.settle();
		this.timer = setTimeout(() => {
			this.timer = undefined;
			if (this.waiting) this.pass();
		}, THIN_MS);
	}
}

export class InputPath {
	/** The last number given out; 0 while this socket's messages go without. */
	private number = 0;
	/** Counts the pointer's positions. */
	private count = 0;
	/** The last position, if nothing with a number came since. */
	private position = '';
	private datagram: ((s: string) => void) | null = null;
	/** What goes in the next datagram, and how often it has been in one. */
	private copies: { line: string; sent: number }[] = [];
	private timer: ReturnType<typeof setTimeout> | undefined;
	private readonly positions: Newest;
	private readonly acks: Newest;

	constructor(private readonly ws: (s: string) => void) {
		this.positions = new Newest(ws);
		this.acks = new Newest(ws);
	}

	/** A new WebSocket: its server knows no numbers yet, and nothing waits for it. */
	reset() {
		this.positions.settle(false);
		this.acks.settle(false);
		this.close();
		this.number = 0;
		this.count = 0;
		this.position = '';
	}

	/** Copies go to `datagram` from here on, behind everything the WebSocket was given. */
	open(datagram: (s: string) => void) {
		if (this.number === 0) this.ws(`n,${++this.number},`);
		this.datagram = datagram;
	}

	close() {
		clearTimeout(this.timer);
		this.datagram = null;
		this.copies = [];
		this.positions.settle();
		this.acks.settle();
	}

	/** Something without a number went on the WebSocket: what follows must not overtake it. */
	mark() {
		if (this.number > 0) this.ws(`n,${++this.number},`);
	}

	/** A text command of the page. */
	send(d: string) {
		const kind = d.split(',', 1)[0];
		if (this.number > 0 && kind === 'm') return this.move(d.slice(2));
		if (this.number === 0 || !NUMBERED.has(kind)) return this.ws(d);
		if (this.position) {
			this.positions.settle(false);
			this.dropPosition();
			this.numbered(this.position);
			this.position = '';
		}
		this.numbered(d);
		if (kind !== 'c') this.flush();
	}

	/** An acknowledgement, which covers those before it. */
	ack(d: string) {
		if (!this.datagram) return this.ws(d);
		this.acks.give(d);
		this.datagram(d);
	}

	private move(at: string) {
		this.position = `mv,${this.number},${++this.count},${at}`;
		if (!this.datagram) return this.ws(this.position);
		this.positions.give(this.position);
		this.dropPosition();
		this.copies.push({ line: this.position, sent: 1 });
		this.flush();
	}

	private dropPosition() {
		this.copies = this.copies.filter((c) => !c.line.startsWith('mv,'));
	}

	/** `d` with the next number, on the WebSocket and, if it is short input, as a copy. */
	private numbered(d: string) {
		const line = `n,${++this.number},${d}`;
		this.ws(line);
		if (this.datagram && line.length <= SHORT && !d.startsWith('c,'))
			this.copies.push({ line, sent: 0 });
	}

	/** Copies that are due go in one datagram; a position again only once the pointer rests. */
	private flush() {
		clearTimeout(this.timer);
		if (!this.datagram || !this.copies.length) return;
		this.datagram(this.copies.map((c) => c.line).join('\n'));
		this.copies = this.copies.filter((c) => ++c.sent <= AGAIN_MS.length);
		const last = this.copies.at(-1);
		if (last)
			this.timer = setTimeout(() => this.flush(), AGAIN_MS[last.sent - 1]);
	}
}
