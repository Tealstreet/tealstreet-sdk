/** One parse of a host envelope's nested `frame` string, shared by the embedder's readers and
 *  `dispatchHostMessage`: on mobile a frame is 100+ KB, parsed twice per envelope before (TEAL-407).
 *  Memoized per envelope object; readers treat the result as read-only. */
const parsedFrames = new WeakMap<object, { frame?: unknown; error?: unknown }>();

/** `JSON.parse(envelope.frame)`, memoized per envelope object; throws the same error on every call. */
export function parseHostedFrame(envelope: { frame: string }): unknown {
  let parsed = parsedFrames.get(envelope);
  if (!parsed) {
    try {
      parsed = { frame: JSON.parse(envelope.frame) };
    } catch (error) {
      parsed = { error };
    }
    parsedFrames.set(envelope, parsed);
  }
  if ('error' in parsed) throw parsed.error;
  return parsed.frame;
}
