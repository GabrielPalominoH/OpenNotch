import { invoke } from "@tauri-apps/api/core";

/**
 * Text-to-speech: Gemini's neural female voice only. If Gemini TTS fails the answer is just shown as text (no other voice).
 * The free tier allows only ~10 TTS requests per model per day, so the whole answer is synthesized in ONE request (two or three
 * only when it is very long) once it is complete, instead of one request per sentence.
 *
 * Voice turns carry `[voz:...]` markers from the model. They are stripped from the visible text and turned into Gemini 3.8
 * `speech_metadata.style` acting directions.
 */

type ToneKey = "gruñir" | "sarcasmo" | "enfado" | "cariño" | "susurro" | "grito" | "normal";
type Tone = { style: string; rate?: number };

// Plain acting directions only. Inline English vocal tags were removed: on some models
// they leaked into the delivery and made the voice sound mechanical.
const TONES: Record<ToneKey, Tone> = {
  gruñir: { style: "grumpy, irritable, low pitched, muttering" },
  sarcasmo: { style: "sarcastic, dry, knowing" },
  enfado: { style: "angry, sharp, louder" },
  cariño: { style: "warm, soft, tender, slightly embarrassed" },
  susurro: { style: "whispering, quiet, intimate, slow", rate: 1.0 },
  grito: { style: "shouting, loud, urgent" },
  normal: { style: "natural, conversational" },
};

const TONE_ALIASES: Record<string, ToneKey> = {
  grunir: "gruñir", grunon: "gruñir", grumpy: "gruñir",
  sarcasmo: "sarcasmo", sarcastico: "sarcasmo", sarcastic: "sarcasmo",
  enfado: "enfado", enfadado: "enfado", enojado: "enfado", angry: "enfado",
  carino: "cariño", carinoso: "cariño", affectionate: "cariño", warm: "cariño",
  susurro: "susurro", susurrando: "susurro", whisper: "susurro", whispering: "susurro",
  grito: "grito", gritando: "grito", shout: "grito", shouting: "grito",
  normal: "normal", neutro: "normal", natural: "normal",
};

const norm = (s: string) => s.toLowerCase().normalize("NFD").replace(/\p{Diacritic}/gu, "");

function toneFor(raw: string): Tone {
  return TONES[TONE_ALIASES[norm(raw.trim())] ?? "normal"];
}

/** Marker-free replies (including the Escuchar button) still get a delivery inferred from punctuation and wording. */
function inferTone(text: string): Tone {
  const t = norm(text);
  if (/!{2,}/.test(text)) return TONES.grito;
  if (/basta|ya esta|me estas|estoy harto|deja de|no soporto/.test(t)) return TONES.enfado;
  if (/claro|por supuesto|genial|que bien|si porque/.test(t)) return TONES.sarcasmo;
  if (/cuidate|me importas|no te preocupes|te cuido|cari/.test(t)) return TONES.cariño;
  if (/\.\.\./.test(text) && text.length < 160) return TONES.susurro;
  return TONES.gruñir; // this persona is grumpy by default
}

/** Unmistakable punctuation can upgrade a wrong marker: two exclamation marks mean a real shout. */
function intensify(tone: Tone, text: string): Tone {
  if (tone !== TONES.grito && /!{2,}/.test(text)) return TONES.grito;
  if (tone === TONES.normal && /\.\.\./.test(text) && text.length < 160) return TONES.susurro;
  return tone;
}

/** Removes the director markers so they never appear in the chat bubble. */
export function stripVoiceMarkers(text: string): string {
  return text.replace(/\[\s*voz\s*:\s*[^\]]+\s*\]/gi, "").trim();
}

type ToneSegment = { text: string; tone: Tone };

/** Splits a reply into stretches that share one tone; an unmarked reply is classified once. */
function splitByTone(text: string): ToneSegment[] {
  const re = /\[\s*voz\s*:\s*([^\]]+)\s*\]/gi;
  const out: ToneSegment[] = [];
  let current: Tone = TONES.normal;
  let last = 0;
  let hasMarker = false;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    hasMarker = true;
    if (m.index > last) {
      const piece = text.slice(last, m.index);
      if (piece.trim()) out.push({ text: piece, tone: intensify(current, piece) });
    }
    current = toneFor(m[1]);
    last = re.lastIndex;
  }
  if (!hasMarker) return text.trim() ? [{ text, tone: inferTone(text) }] : [];
  const rest = text.slice(last);
  if (rest.trim()) out.push({ text: rest, tone: intensify(current, rest) });
  return out;
}

/** Markdown / symbols that must not be read aloud. */
export function speakable(text: string): string {
  return text
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/`([^`]*)`/g, "$1")
    .replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/https?:\/\/\S+/g, "")
    .replace(/^\s*[-*•]\s+/gm, "")
    .replace(/[*_#>~|]/g, "")
    .replace(/\p{Extended_Pictographic}/gu, "")
    .replace(/\s+/g, " ")
    .trim();
}

/** Splits off complete sentences; returns them plus the unfinished remainder. */
export function splitSentences(buf: string, final = false): { done: string[]; rest: string } {
  const done: string[] = [];
  const re = /[\s\S]*?(?:[.!?…]+["')\]]?(?=\s)|\n)/y;
  let pos = 0;
  let acc = "";
  for (;;) {
    re.lastIndex = pos;
    const m = re.exec(buf);
    if (!m) break;
    pos += m[0].length;
    acc += m[0];
    // very short pieces ("Sí.", "Ok.") are merged with the next sentence: one utterance sounds more natural
    if (acc.trim().length >= 18) {
      done.push(acc);
      acc = "";
    }
  }
  let rest = acc + buf.slice(pos);
  if (final && rest.trim()) {
    done.push(rest);
    rest = "";
  }
  return { done, rest };
}

/** Gemini TTS clip as a playable blob URL; rejects when unavailable (quota, offline...). */
async function neuralClip(text: string, style: string): Promise<string> {
  const b64 = await invoke<string>("tts_synthesize", { text, style }); // Gemini TTS (female neural voice + turn style)
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return URL.createObjectURL(new Blob([bytes], { type: "audio/wav" }));
}

export class Speaker {
  #buf = "";
  #pending = 0;
  #ended = false;
  #gen = 0;
  #chain: Promise<void> = Promise.resolve();
  #audio: HTMLAudioElement | null = null;
  onStart: () => void = () => {};
  /** called with the raw sentence text right when its audio starts */
  onSentence: (raw: string) => void = () => {};
  onIdle: () => void = () => {};
  onError: (message: string) => void = () => {};

  reset() {
    this.stop();
    this.#ended = false;
  }

  feed(delta: string) {
    this.#buf += delta; // just collect: the voice is requested when the answer is complete
  }

  /** The answer is complete: speak it with the right tone (one clip per ~600 characters), then report idle. */
  end() {
    const raw = this.#buf;
    this.#buf = "";
    for (const seg of splitByTone(raw)) {
      const { done } = splitSentences(seg.text, true);
      let chunk = "";
      for (const sentence of done) {
        if (chunk && chunk.length + sentence.length > 600) {
          this.#say(chunk, seg.tone);
          chunk = "";
        }
        chunk += sentence;
      }
      if (chunk.trim()) this.#say(chunk, seg.tone);
    }
    this.#ended = true;
    this.#check();
  }

  stop() {
    this.#gen++;
    this.#buf = "";
    this.#pending = 0;
    this.#ended = true;
    this.#chain = Promise.resolve();
    if (this.#audio) {
      this.#audio.pause();
      this.#audio = null;
    }
  }

  /** Sentences are synthesized right away (in parallel) but played strictly in order. */
  #say(raw: string, tone: Tone = TONES.normal) {
    const text = speakable(raw);
    if (!text) return;
    const gen = this.#gen;
    this.#pending++;
    const clip = neuralClip(text, tone.style).then(
      (url) => {
        if (gen !== this.#gen) {
          URL.revokeObjectURL(url);
          return null;
        }
        return url;
      },
      (err) => {
        if (gen === this.#gen) this.onError(String(err));
        return null;
      },
    );
    this.#chain = this.#chain.then(async () => {
      const url = await clip;
      if (gen !== this.#gen) {
        if (url) URL.revokeObjectURL(url);
        return;
      }
      if (url) await this.#play(url, gen, raw, tone.rate ?? 1.1);
      else await this.#silent(gen, raw);
      if (gen !== this.#gen) return;
      this.#pending = Math.max(0, this.#pending - 1);
      this.#check();
    });
  }

  #play(url: string, gen: number, raw: string, rate = 1.1): Promise<void> {
    return new Promise((resolve) => {
      const a = new Audio(url);
      a.playbackRate = rate; // slightly faster, without the chipmunk/robot edge of 1.2; susurro stays 1.0
      this.#audio = a;
      let cleaned = false;
      const done = () => {
        if (cleaned) return;
        cleaned = true;
        URL.revokeObjectURL(url);
        resolve();
      };
      a.onended = done;
      a.onerror = done;
      a.onpause = () => gen !== this.#gen && done();
      a.play().then(
        () => {
          if (gen !== this.#gen) {
            a.pause();
            done();
            return;
          }
          this.onStart();
          this.onSentence(raw);
        },
        done,
      );
    });
  }

  /** Gemini TTS failed: no other voice, but the text still has to appear. */
  #silent(gen: number, raw: string): Promise<void> {
    if (gen === this.#gen) this.onSentence(raw);
    return Promise.resolve();
  }

  #check() {
    if (this.#ended && this.#pending === 0) this.onIdle();
  }
}
