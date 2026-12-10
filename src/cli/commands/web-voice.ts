export const maxVoiceBytes = 2 * 1024 * 1024;
export const maxVoiceSeconds = 60;
export type Recording = Voice & { seconds: number };
export type Voice = { mimeType: 'audio/webm' | 'audio/mp4'; bytes: Uint8Array };
