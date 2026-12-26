// Servers that help to find a direct way between browser and streamer. A STUN
// server only tells both sides their own public address.
//
// Some networks allow no direct connection at all. A TURN server of your own
// helps there, but then carries the whole stream (about 15 Mbit/s per viewer):
//   { urls: "turn:turn.example.com:3478", username: "…", credential: "…" }
// Everybody who opens the page can read these credentials.
//
// Changes need a new build.
export const ICE_SERVERS: RTCIceServer[] = [{ urls: ["stun:stun.cloudflare.com:3478", "stun:stun.l.google.com:19302"] }];
