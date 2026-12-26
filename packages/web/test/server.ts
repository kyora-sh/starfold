// A WebSocket server for the link and embed tests: records every connection's path,
// subprotocols, messages and when it arrived.
export interface Conn {
	path: string;
	protocols: string | null;
	at: number;
	got: string[];
	closed: boolean;
	ws?: Bun.ServerWebSocket<number>;
}

export function fakeServer() {
	const conns: Conn[] = [];
	const server = Bun.serve<number>({
		port: 0,
		fetch(req, srv) {
			const u = new URL(req.url);
			const protocols = req.headers.get('sec-websocket-protocol');
			conns.push({
				path: u.pathname + u.search,
				protocols,
				at: Date.now(),
				got: [],
				closed: false,
			});
			const chosen = protocols?.split(',')[0].trim();
			return srv.upgrade(req, {
				data: conns.length - 1,
				headers: chosen ? { 'Sec-WebSocket-Protocol': chosen } : undefined,
			})
				? undefined
				: new Response('no upgrade', { status: 400 });
		},
		websocket: {
			open(ws) {
				conns[ws.data].ws = ws;
			},
			message(ws, m) {
				conns[ws.data].got.push(String(m));
			},
			close(ws) {
				conns[ws.data].closed = true;
			},
		},
	});
	return {
		conns,
		url: `ws://127.0.0.1:${server.port}/desk/ws`,
		stop: () => server.stop(true),
	};
}

/** What worker-quic.ts makes of a session to each port; `brings` sends a keyframe of epoch 1,
 * frame 30, once it has the token, `half` one of the two stripes of such a frame, and `dies`
 * ends 100 ms after bringing it. `replaced` brings half of one too, and then a
 * whole one that the lost half was given up for. */
export const QUIC_PORT = {
	neverReady: 1,
	ready: 2,
	refused: 3,
	brings: 4,
	half: 5,
	dies: 6,
	replaced: 7,
	goesOn: 8,
};

/** One stripe of `parts` of a protocol 2 keyframe, without a picture in it. */
export function keyframe(
	epoch: number,
	frame: number,
	parts = 1,
	stripe = 0
): Uint8Array<ArrayBuffer> {
	const b = new Uint8Array(24);
	b.set([5, 1, 0, 0, 0, frame]);
	b[10] = stripe;
	b[12] = parts;
	b[19] = epoch;
	return b;
}

/** A picture that needs the one before it. */
export function delta(epoch: number, frame: number) {
	const b = keyframe(epoch, frame);
	b[1] = 0;
	return b;
}

export const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

export function until(f: () => boolean, ms = 2000): Promise<void> {
	const end = Date.now() + ms;
	return new Promise((resolve, reject) => {
		const check = () => {
			if (f()) return resolve();
			if (Date.now() > end) return reject(new Error('timed out'));
			setTimeout(check, 5);
		};
		check();
	});
}
