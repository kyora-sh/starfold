// Wire protocol between the browser and the server (src/server.rs), and the messages
// the page and its worker exchange. One WebSocket carries everything: binary messages
// start with a type byte, text messages are JSON from the server and short
// comma-separated commands from the client.

/** Type byte of binary messages. */
export const Bin = {
	/** Server: H.264 stripe update (16-byte header, then Annex-B). */
	Video: 0x01,
	/** Server, protocol 2: a stripe update of the negotiated codec (20-byte header with the epoch). */
	VideoV2: 0x05,
	/** Server: Opus desktop audio. */
	Audio: 0x02,
	/** Server: cursor image (RGBA). */
	Cursor: 0x03,
	/** Server: clipboard image (PNG). */
	ClipImage: 0x04,
	/** Client: clipboard image (PNG). */
	ClipImageUp: 0x11,
	/** Client: microphone Opus packet. */
	MicOpus: 0x12,
	/** Client: microphone PCM (s16le mono 48 kHz). */
	MicPcm: 0x13,
} as const;

/** A horizontal band of the screen encoded as its own H.264 stream: [y, height]. */
export type Stripe = [y: number, h: number];

export interface FilesConfig {
	upload: boolean;
	download: boolean;
	/** Folder (relative to the shared root) the panel opens and uploads into. */
	dir: string;
}

export interface Hello {
	t: 'hello';
	w: number;
	h: number;
	/** The server's platform: 'linux' (X11) or 'macos'. */
	os?: string;
	audio: boolean;
	mic?: boolean;
	stripes?: Stripe[];
	files?: FilesConfig;
	/** The server only shows the desktop: the viewer cannot send input. */
	readOnly?: boolean;
	/** Dynamic resolution: desktop pixels per CSS pixel of the viewer's window. */
	resize?: { scale: number };
	/** 2: the server negotiates codecs (absent from older servers). */
	protocol?: number;
	/** Generation of `videoOffers`, echoed in the capability hello. */
	offer?: number;
	videoOffers?: VideoOffer[];
}

/** What a decoder is configured with for one stripe. */
export interface DecoderConfig {
	codec: string;
	codedWidth: number;
	codedHeight: number;
}

export interface StripeConfig {
	i: number;
	y: number;
	h: number;
	config: DecoderConfig;
}

/** A codec the server can stream now, with every stripe's configuration. */
export interface VideoOffer {
	codec: 'h264' | 'hevc' | 'av1';
	format: string;
	stripes: StripeConfig[];
}

export type Implementation = 'webcodecs' | 'dav1d-wasm';

/** One configuration the decoder accepted, exactly as tested. */
export interface DecodeEntry extends DecoderConfig {
	implementation: Implementation;
	hardwareAcceleration?: HardwareAcceleration;
}

/** Protocol 2: the configuration of everything sent in `epoch` (or that none decodes here). */
export type CodecMessage =
	| ({
			t: 'codec';
			epoch: number;
			w: number;
			h: number;
			/** The server's encoder for this codec, and whether it is hardware. */
			backend?: string;
			hardware?: boolean;
			error?: undefined;
	  } & VideoOffer)
	| { t: 'codec'; epoch: number; error: string };

/** JSON text messages from the server. */
export type ServerMessage =
	| Hello
	| CodecMessage
	| { t: 'ping'; s: number }
	| { t: 'clip'; d: string }
	| { t: 'mic'; on: boolean }
	/** The answer to `media,quic`; without `quic`, the server has no QUIC listener. */
	| {
			t: 'media-offer';
			quic?: number;
			token?: string;
			cert?: string;
			/** The server reads copies of the input in this session's datagrams. */
			input?: number;
	  }
	/** Video and audio come on `on` from here. */
	| { t: 'media'; on: string }
	| { t: 'close' };

/** Text commands to the server. */
export const cmd = {
	ack: (frame: number) => `a,${frame}`,
	move: (x: number, y: number) => `m,${x},${y}`,
	button: (button: number, down: boolean) => `b,${button},${down ? 1 : 0}`,
	/** Scroll in desktop pixels; the server turns it into smooth scrolling or wheel clicks. */
	scroll: (dx: number, dy: number) => `sp,${dx.toFixed(1)},${dy.toFixed(1)}`,
	key: (keysym: number, down: boolean) => `k,${keysym},${down ? 1 : 0}`,
	releaseAll: 'r',
	clipboard: (text: string) => `c,${text}`,
	video: (on: boolean) => `v,${on ? 1 : 0}`,
	audio: (on: boolean) => `au,${on ? 1 : 0}`,
	mic: (on: boolean) => `mi,${on ? 1 : 0}`,
	/** Ask for a desktop of this size (dynamic resolution). */
	resize: (w: number, h: number) => `sz,${w},${h}`,
	keyframe: 'kf',
	pong: (sent: number) => `po,${sent}`,
	/** Ask for video and audio on a connection of their own. */
	media: (on: 'quic' | 'ws') => `media,${on}`,
} as const;

/** Protocol 2 messages to the server (JSON; acks and keyframe requests carry the epoch). */
export const msg = {
	/** `early`: pictures that come before codec-ready are kept (`isEarly`). */
	hello: (offer: number | undefined, decode: DecodeEntry[], hz?: number) =>
		JSON.stringify({ t: 'hello', v: 2, offer, decode, hz, early: true }),
	slow: () => JSON.stringify({ t: 'slow' }),
	hz: (hz: number) => JSON.stringify({ t: 'hz', hz }),
	ready: (epoch: number) => JSON.stringify({ t: 'codec-ready', epoch }),
	error: (epoch: number, reason: string) =>
		JSON.stringify({ t: 'codec-error', epoch, reason }),
	ack: (epoch: number, frame: number) =>
		JSON.stringify({ t: 'ack', epoch, frame }),
	keyframe: (epoch: number) => JSON.stringify({ t: 'keyframe', epoch }),
} as const;

/** Header of a video message (after the type byte). */
export interface VideoHeader {
	key: boolean;
	frame: number;
	/** Server-side pipeline time (capture to send), in 0.1 ms. */
	pipe: number;
	stripe: number;
	/** Stripe updates that make up this frame. */
	parts: number;
	/** Protocol 2 only. */
	epoch?: number;
}

export function parseVideoHeader(b: Uint8Array): VideoHeader {
	const u32 = (i: number) =>
		((b[i] << 24) | (b[i + 1] << 16) | (b[i + 2] << 8) | b[i + 3]) >>> 0;
	return {
		key: (b[1] & 1) === 1,
		frame: u32(2),
		pipe: u32(6),
		stripe: b[10],
		parts: b[12],
		epoch: b[0] === Bin.VideoV2 ? u32(16) : undefined,
	};
}
export const VIDEO_HEADER_BYTES = 16;
export const VIDEO_V2_HEADER_BYTES = 20;

/** Whether a video message is for what the decoders are set up for: protocol 1 before
 * and without a protocol 2 hello, else this epoch once its decoders are ready. */
export function isCurrent(
	h: VideoHeader,
	proto: number,
	epoch: number,
	ready: boolean
): boolean {
	const v2 = h.epoch !== undefined;
	if (v2 !== (proto === 2)) return false;
	return !v2 || (ready && h.epoch === epoch);
}

/** whether a video message is for decoders still to come: this epoch's while they are being
 * set up, or a later epoch's, which over QUIC can overtake its `codec` message. */
export function isEarly(
	h: VideoHeader,
	proto: number,
	epoch: number,
	settingUp: boolean
): boolean {
	if (h.epoch === undefined || proto !== 2) return false;
	return h.epoch > epoch || (settingUp && h.epoch === epoch);
}

// ---- page <-> worker ----

export interface StripeFrame {
	i: number;
	y: number;
	frame: VideoFrame;
}

export interface Stats {
	t: 'stats';
	fps: number;
	kbps: number;
	/** Time from a frame's first stripe arriving to its presentation, mean and percentiles. */
	decodeMs: number;
	decodeP50: number;
	decodeP95: number;
	pipeMs: number;
	codec: string | null;
	implementation: Implementation | null;
	/** The acceleration preference WebCodecs accepted: a hint, not proof of hardware. */
	hw: HardwareAcceleration | null;
	/** Protocol 2: the server's encoder, e.g. `videotoolbox (hw)`. */
	encoder: string | null;
	stripes: number;
	dropped: number;
	queue: number;
	/** Where the video and audio come: the WebSocket, or QUIC through WebTransport. */
	media: 'ws' | 'quic';
}

/** Worker -> page. The worker numbers connections in the hellos it forwards. */
export type FromWorker =
	| { t: 'frames'; parts: StripeFrame[] }
	/** Where the worker presents from now on; dav1d-wasm pictures go to the canvas. */
	| { t: 'surface'; s: 'video' | 'canvas' }
	/** The worker painted its first frame onto the canvas. */
	| { t: 'painted' }
	/** The served page only; embedded, the lifecycle has its own port (life.ts). */
	| { t: 'status'; s: 'open' | 'closed' }
	| { t: 'cursor'; buf: ArrayBuffer }
	| { t: 'clipImage'; buf: ArrayBuffer }
	| { t: 'log'; s: string }
	| Stats
	| (Hello & { conn: number })
	| Exclude<ServerMessage, Hello | { t: 'ping' } | { t: 'close' }>;

/** Page -> worker. */
export type ToWorker =
	| {
			t: 'init';
			canvas: OffscreenCanvas;
			url: string;
			presentToMain: boolean;
			/** Every message binary with a kind byte (frame.ts), for binary-only hops. */
			framed?: boolean;
			/**
			 * Embedded (`mount`): connect only when asked over `life` (life.ts), with
			 * `protocols`, and never again on its own.
			 */
			embed?: { protocols?: string[]; life: MessagePort };
	  }
	| { t: 'send'; d: string }
	| { t: 'resize'; conn: number; w: number; h: number }
	| { t: 'sendBin'; d: ArrayBuffer }
	| { t: 'video'; on: boolean }
	| { t: 'hz'; hz: number }
	| { t: 'audioPort'; port: MessagePort };

/** Worker -> desktop audio worklet: one decoded chunk, planar. */
export interface PcmChunk {
	l: Float32Array;
	r: Float32Array;
}
