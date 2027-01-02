// Pure Engine Bus item framing and the protobuf wire types used by the contracts.
import type { BusStream, BusStreamFrame } from "./process";

export function check(valid: unknown): asserts valid {
  if (!valid) throw new Error("invalid Engine Bus input");
}

const utf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
export const text = (data: Uint8Array) => utf8.decode(data);

type Scalar = number | bigint | Uint8Array;
type Field = [number, Scalar | string | boolean | undefined];

function uint(value: bigint | number): number[] {
  if (typeof value === "number") check(Number.isSafeInteger(value));
  let n = BigInt(value);
  check(0n <= n && n < (1n << 64n));
  const bytes: number[] = [];
  while (n >= 128n) {
    bytes.push(Number(n & 127n) | 128);
    n >>= 7n;
  }
  bytes.push(Number(n));
  return bytes;
}

/** Encode unsigned integers, booleans, UTF-8 strings and length-delimited fields.
 * Only undefined means absent. Repeat the tag for repeated values. */
export function proto(...fields: Field[]): Buffer {
  const chunks: Uint8Array[] = [];
  for (const [tag, value] of fields) {
    if (value === undefined) continue;
    if (typeof value === "string" || value instanceof Uint8Array) {
      const body = typeof value === "string" ? Buffer.from(value) : value;
      chunks.push(Buffer.from([...uint(tag * 8 + 2), ...uint(body.length)]), body);
    } else {
      chunks.push(Buffer.from([...uint(tag * 8), ...uint(typeof value === "boolean" ? +value : value)]));
    }
  }
  return Buffer.concat(chunks);
}

function varint(data: Uint8Array, offset: number): [bigint, number] {
  let value = 0n;
  for (let shift = 0n; shift <= 63n; shift += 7n) {
    check(offset < data.length);
    const b = data[offset++];
    check(shift < 63n || b <= 1);
    value |= BigInt(b & 127) << shift;
    if (!(b & 128)) return [value, offset];
  }
  throw new Error("invalid protobuf integer");
}

/** A view over one protobuf message. Raw bytes and nested messages borrow the input. */
export class Fields {
  private readonly values = new Map<number, Scalar[]>();

  constructor(data: Uint8Array) {
    let i = 0;
    while (i < data.length) {
      const [key, afterKey] = varint(data, i);
      const tag = Number(key >> 3n);
      const wire = Number(key & 7n);
      check(tag > 0 && tag < 1 << 29);
      let field: Scalar;
      if (wire === 1) {
        i = afterKey + 8;
        check(i <= data.length);
        field = new DataView(data.buffer, data.byteOffset + afterKey, 8).getFloat64(0, true);
      } else {
        check(wire === 0 || wire === 2);
        const [value, start] = varint(data, afterKey);
        i = start + (wire === 0 ? 0 : Number(value));
        check(i <= data.length);
        field = wire === 0 ? value : data.subarray(start, i);
      }
      const prev = this.values.get(tag);
      if (prev) prev.push(field);
      else this.values.set(tag, [field]);
    }
  }

  has(tag: number) { return this.values.has(tag); }

  private field(tag: number) {
    const fields = this.values.get(tag);
    check(!fields || fields.length === 1);
    return fields?.[0];
  }

  long(tag: number) {
    const value = this.field(tag) ?? 0n;
    check(typeof value === "bigint");
    return value;
  }

  number(tag: number) {
    const value = Number(this.long(tag));
    check(Number.isSafeInteger(value));
    return value;
  }

  double(tag: number) {
    const value = this.field(tag) ?? 0;
    check(typeof value === "number");
    return value;
  }

  bytes(tag: number) {
    const value = this.field(tag) ?? new Uint8Array(0);
    check(value instanceof Uint8Array);
    return value;
  }

  text(tag: number) { return text(this.bytes(tag)); }

  list(tag: number) {
    return (this.values.get(tag) ?? []).map(value => {
      check(value instanceof Uint8Array);
      return value;
    });
  }

  longs(tag: number) {
    const result: bigint[] = [];
    for (const value of this.values.get(tag) ?? []) {
      if (typeof value === "bigint") result.push(value);
      else {
        check(value instanceof Uint8Array);
        for (let i = 0; i < value.length;) {
          const [n, end] = varint(value, i);
          result.push(n);
          i = end;
        }
      }
    }
    return result;
  }
}

export class DecisionStream {
  private readonly frames: AsyncIterator<BusStreamFrame>;
  private seq = 0;
  private record: Buffer = Buffer.alloc(0);
  private readonly output: Buffer;
  private pending = 0;

  constructor(private readonly stream: BusStream) {
    this.frames = stream[Symbol.asyncIterator]();
    const capacity = Math.min(65536, stream.peerByteCredit ?? 65536);
    check(capacity > 0);
    this.output = Buffer.allocUnsafe(capacity);
  }

  private async take(size: number): Promise<Buffer> {
    if (this.record.length >= size) {
      const data = this.record.subarray(0, size);
      this.record = this.record.subarray(size);
      return data;
    }
    const parts = this.record.length ? [this.record] : [];
    let need = size - this.record.length;
    while (need > 0) {
      const { value: frame, done } = await this.frames.next();
      check(!done && frame.seq === ++this.seq && !frame.flags && frame.payload_base64);
      const data = Buffer.from(frame.payload_base64, "base64");
      check(data.length > 0);
      this.record = data.subarray(need);
      if (parts.length === 0 && data.length >= need) return data.subarray(0, need);
      parts.push(data.subarray(0, need));
      need -= data.length;
    }
    return Buffer.concat(parts, size);
  }

  async read(expected?: number): Promise<[number, Buffer]> {
    const header = await this.take(5);
    const tag = header[0];
    check(tag > 0 && (expected === undefined || tag === expected));
    return [tag, await this.take(header.readUInt32LE(1))];
  }

  async fields(tag: number) { return new Fields((await this.read(tag))[1]); }

  async write(tag: number, bytes: Uint8Array) {
    const header = Buffer.allocUnsafe(5);
    header[0] = tag;
    header.writeUInt32LE(bytes.length, 1);
    for (const data of [header, bytes]) {
      for (let i = 0; i < data.length;) {
        const n = Math.min(this.output.length - this.pending, data.length - i);
        this.output.set(data.subarray(i, i + n), this.pending);
        i += n;
        this.pending += n;
        if (this.pending === this.output.length) await this.flush();
      }
    }
  }

  async flush() {
    if (this.pending) {
      const payload_base64 = this.output.toString("base64", 0, this.pending);
      this.pending = 0;
      await this.stream.sendFrame(undefined, { payload_base64 });
    }
  }

  async finish() {
    await this.flush();
    await this.stream.end();
  }
}

export function variant<T extends string>(index: number, names: readonly T[]) {
  const name = names[index - 1];
  check(name);
  return name;
}

export async function string(io: DecisionStream, tag: number) {
  return text((await io.read(tag))[1]);
}

/** A packed repeated uint64 field. */
export function packed(values?: readonly bigint[]) {
  if (!values?.length) return undefined;
  const bytes = Buffer.allocUnsafe(values.length * 10);
  let pos = 0;
  for (const value of values) {
    for (const b of uint(value)) bytes[pos++] = b;
  }
  return bytes.subarray(0, pos);
}
