// Loaded after worker-preload.ts: the worker as the page starts it for `?nohwdecode`, in a browser
// that decodes everything in hardware.
Object.assign(globalThis, {
	location: new URL('http://localhost/worker.js?v=0a#?nohwdecode'),
	VideoDecoder: { isConfigSupported: async () => ({ supported: true }) },
});
