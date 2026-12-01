/**
 * Private FFI bindings for librebar_ffi. Do not import directly.
 */

const libName = Deno.build.os === "darwin"
  ? "librebar_ffi.dylib"
  : Deno.build.os === "windows"
  ? "rebar_ffi.dll"
  : "librebar_ffi.so";

const libPath = Deno.env.get("REBAR_LIB_PATH") ?? libName;

export const lib = Deno.dlopen(libPath, {
  rebar_runtime_new: {
    parameters: ["u64"],
    result: "pointer",
  },
  rebar_runtime_free: {
    parameters: ["pointer"],
    result: "void",
  },
  rebar_spawn_with_data: {
    parameters: ["pointer", "function", "u64", "buffer"],
    result: "i32",
  },
  rebar_send_bytes: {
    parameters: ["pointer", "u64", "u64", "buffer", "usize"],
    result: "i32",
  },
  rebar_register: {
    parameters: ["pointer", "buffer", "usize", { struct: ["u64", "u64"] }],
    result: "i32",
  },
  rebar_whereis: {
    parameters: ["pointer", "buffer", "usize", "buffer"],
    result: "i32",
  },
  rebar_send_named_bytes: {
    parameters: ["pointer", "buffer", "usize", "buffer", "usize"],
    result: "i32",
  },
});

// Callback definition for rebar_spawn_with_data: (pid, user data)
export const processCallbackDef = {
  parameters: [{ struct: ["u64", "u64"] }, "u64"],
  result: "void",
} as const;
