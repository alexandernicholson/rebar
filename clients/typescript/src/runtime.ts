import { checkError } from "./errors.ts";
import { lib, processCallbackDef } from "./ffi.ts";
import { Pid } from "./types.ts";
import type { Actor } from "./actor.ts";

/** Passed to Actor.handleMessage. Provides messaging capabilities. */
export class Context {
  constructor(
    private readonly _pid: Pid,
    private readonly _runtime: Runtime,
  ) {}

  /** Return this process's PID. */
  self(): Pid {
    return this._pid;
  }

  /** Send a message to another process. */
  send(dest: Pid, data: Uint8Array): void {
    this._runtime.send(dest, data);
  }

  /** Register a name for a PID. */
  register(name: string, pid: Pid): void {
    this._runtime.register(name, pid);
  }

  /** Look up a PID by name. */
  whereis(name: string): Pid {
    return this._runtime.whereis(name);
  }

  /** Send a message to a named process. */
  sendNamed(name: string, data: Uint8Array): void {
    this._runtime.sendNamed(name, data);
  }
}

type ProcessCallback = Deno.UnsafeCallback<typeof processCallbackDef>;

/** Manages a Rebar actor runtime. Implements Disposable for `using`. */
export class Runtime implements Disposable {
  private ptr: Deno.PointerValue;
  /**
   * Actors whose process has not started yet, keyed by the user data handed
   * to rebar_spawn_with_data. The trampoline removes an entry when its
   * process starts, so this only holds actors still waiting to start.
   */
  private pending = new Map<bigint, Actor>();
  private nextKey = 0n;
  /** One C callback serves every spawn of this runtime (created on first use). */
  private trampoline: ProcessCallback | null = null;

  constructor(nodeId: number | bigint = 1n) {
    this.ptr = lib.symbols.rebar_runtime_new(BigInt(nodeId));
    if (this.ptr === null) {
      throw new Error("failed to create Rebar runtime");
    }
  }

  /** Free the runtime. Safe to call multiple times. */
  close(): void {
    if (this.ptr !== null) {
      lib.symbols.rebar_runtime_free(this.ptr);
      this.ptr = null;
      // No callback runs once the runtime is freed.
      this.trampoline?.close();
      this.trampoline = null;
      this.pending.clear();
    }
  }

  [Symbol.dispose](): void {
    this.close();
  }

  /** Send a message to a process by PID. */
  send(dest: Pid, data: Uint8Array): void {
    const rc = lib.symbols.rebar_send_bytes(
      this.ptr,
      dest.nodeId,
      dest.localId,
      data as BufferSource,
      BigInt(data.byteLength),
    );
    checkError(rc);
  }

  /** Register a name for a PID. */
  register(name: string, pid: Pid): void {
    const nameBytes = new TextEncoder().encode(name);
    const pidBuf = new BigUint64Array([BigInt(pid.nodeId), BigInt(pid.localId)]);
    const rc = lib.symbols.rebar_register(
      this.ptr,
      nameBytes as BufferSource,
      BigInt(nameBytes.byteLength),
      pidBuf as unknown as BufferSource,
    );
    checkError(rc);
  }

  /** Look up a PID by name. */
  whereis(name: string): Pid {
    const nameBytes = new TextEncoder().encode(name);
    const pidBuf = new BigUint64Array(2);
    const rc = lib.symbols.rebar_whereis(
      this.ptr,
      nameBytes as BufferSource,
      BigInt(nameBytes.byteLength),
      pidBuf as unknown as BufferSource,
    );
    checkError(rc);
    return new Pid(pidBuf[0], pidBuf[1]);
  }

  /** Send a message to a named process. */
  sendNamed(name: string, data: Uint8Array): void {
    const nameBytes = new TextEncoder().encode(name);
    const rc = lib.symbols.rebar_send_named_bytes(
      this.ptr,
      nameBytes as BufferSource,
      BigInt(nameBytes.byteLength),
      data as BufferSource,
      BigInt(data.byteLength),
    );
    checkError(rc);
  }

  /** Spawn a new process backed by the given Actor. */
  spawnActor(actor: Actor): Pid {
    const pidBuf = new BigUint64Array(2);
    const key = ++this.nextKey;
    this.pending.set(key, actor);
    const rc = lib.symbols.rebar_spawn_with_data(
      this.ptr,
      this.processTrampoline().pointer,
      key,
      pidBuf as unknown as BufferSource,
    );
    if (rc !== 0) {
      // The callback never runs when spawning fails.
      this.pending.delete(key);
    }
    checkError(rc);
    return new Pid(pidBuf[0], pidBuf[1]);
  }

  /** The C callback shared by every spawn of this runtime. */
  private processTrampoline(): ProcessCallback {
    this.trampoline ??= new Deno.UnsafeCallback(
      processCallbackDef,
      (pidStruct: Uint8Array, key: bigint) => {
        const actor = this.pending.get(key);
        if (actor === undefined) return;
        this.pending.delete(key);
        // Deno passes a struct parameter as a Uint8Array of its raw bytes:
        // two little-endian u64 fields (node_id, local_id).
        const view = new DataView(
          pidStruct.buffer,
          pidStruct.byteOffset,
          pidStruct.byteLength,
        );
        const pid = new Pid(
          view.getBigUint64(0, true),
          view.getBigUint64(8, true),
        );
        actor.handleMessage(new Context(pid, this), null);
      },
    );
    return this.trampoline;
  }
}
