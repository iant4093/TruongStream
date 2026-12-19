import { describe, expect, it } from 'vitest';
import { decodeFramePacket } from '../src/services/framePacket';

function pack(meta: object, ...parts: number[][]): ArrayBuffer {
  const metaBytes = new TextEncoder().encode(JSON.stringify(meta));
  const body = parts.flat();
  const out = new Uint8Array(4 + metaBytes.length + body.length);
  new DataView(out.buffer).setUint32(0, metaBytes.length, true);
  out.set(metaBytes, 4);
  out.set(body, 4 + metaBytes.length);
  return out.buffer;
}

describe('decodeFramePacket', () => {
  it('reads the meta and both JPEGs from a packed frame', async () => {
    const packet = decodeFramePacket(
      pack(
        { gradedLen: 3, ungradedLen: 2, sequence: 9, capabilities: null },
        [255, 216, 1],
        [255, 216],
      ),
    );
    expect(packet?.meta.sequence).toBe(9);
    expect(new Uint8Array(await packet!.graded.arrayBuffer())).toEqual(
      new Uint8Array([255, 216, 1]),
    );
    expect(new Uint8Array(await packet!.ungraded!.arrayBuffer())).toEqual(
      new Uint8Array([255, 216]),
    );
  });

  it('treats an empty reply as no new frame and leaves out a missing ungraded JPEG', () => {
    expect(decodeFramePacket(new ArrayBuffer(0))).toBeNull();
    const packet = decodeFramePacket(pack({ gradedLen: 1, ungradedLen: null }, [7]));
    expect(packet?.ungraded).toBeNull();
  });
});
