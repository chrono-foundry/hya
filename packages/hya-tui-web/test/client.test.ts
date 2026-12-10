import { beforeAll, expect, test } from "bun:test"
import { join } from "node:path"
import { runInNewContext } from "node:vm"

class Socket extends EventTarget {
  static readonly OPEN = 1
  static readonly CLOSED = 3
  readyState = Socket.OPEN
  readonly sent: string[] = []
  send(frame: string) { this.sent.push(frame) }
  close(code = 1006) { this.readyState = Socket.CLOSED; this.dispatchEvent(Object.assign(new Event("close"), { code })) }
}

let clientBundle = ""
beforeAll(async () => {
  const build = await Bun.build({ entrypoints: [join(import.meta.dir, "../web/client.ts")], target: "browser", format: "iife", external: ["@xterm/xterm", "@xterm/addon-fit"] })
  expect(build.success).toBe(true)
  clientBundle = await build.outputs[0]!.text()
})

// Runs the real browser entrypoint in a VM with a fake DOM, terminal, and WebSocket.
function loadClient() {
  const el = new EventTarget(), socket = new Socket(), notices: string[] = [], written: string[] = []
  const noop = () => {}
  class Terminal {
    cols = 80; rows = 24
    loadAddon = noop; open = noop; onData = noop; onBinary = noop; onResize = noop; focus = noop; onTitleChange = noop; paste = noop
    parser = { registerOscHandler: noop }
    write(t: string) { written.push(t) }
  }
  const window = {} as { hyaTerm?: { connected: boolean } }
  runInNewContext(clientBundle, {
    require: (id: string) => id === "@xterm/xterm" ? { Terminal } : { FitAddon: class { fit = noop } },
    location: new URL("http://127.0.0.1/"), window,
    document: { getElementById: () => el, createElement: () => ({}), body: { append: (node: { textContent: string }) => notices.push(node.textContent) } },
    WebSocket: Object.assign(function () { return socket }, { OPEN: Socket.OPEN, CLOSED: Socket.CLOSED }),
    ResizeObserver: class { observe = noop },
    fetch: async () => Response.json({}), URL, URLSearchParams, TextEncoder, Uint8Array, btoa,
    setTimeout: noop, // the notice's removal timer
  })
  const drop = (file: File) => el.dispatchEvent(Object.assign(new Event("drop", { cancelable: true }), { dataTransfer: { files: [file] } }))
  return { socket, notices, written, drop, hook: () => window.hyaTerm! }
}

async function until(check: () => boolean) {
  const deadline = Date.now() + 2000
  while (!check()) {
    if (Date.now() > deadline) throw new Error("timed out")
    await Bun.sleep(5)
  }
}

test("client: uploads in flight at close or dropped after it show a Not uploaded notice, and the close is shown", async () => {
  const { socket, notices, written, drop, hook } = await loadClient()
  socket.dispatchEvent(new Event("open"))
  expect(hook().connected).toBe(true)
  drop(new File(["one small upload"], "in-flight.txt"))
  await until(() => socket.sent.length === 1)
  expect(JSON.parse(socket.sent[0]!).upload.name).toBe("in-flight.txt")
  socket.close(1011)
  expect(hook().connected).toBe(false)
  expect(written.join("")).toContain("[connection closed (1011)]")
  drop(new File(["one small upload"], "after-close.txt"))
  await until(() => notices.some((n) => n.includes("after-close.txt")))
  expect(socket.sent).toHaveLength(1)
  expect(notices).toEqual(["Not uploaded · in-flight.txt: connection closed", "Not uploaded · after-close.txt: not connected"])
})

test("client: a file over the upload limit is refused without closing the socket", async () => {
  const { socket, notices, drop } = await loadClient()
  socket.dispatchEvent(new Event("open"))
  drop(new File([new Uint8Array(20 * 1024 * 1024 + 1)], "big.bin"))
  await until(() => notices.length === 1)
  expect(notices).toEqual(["Not uploaded · big.bin: larger than 20 MiB"])
  expect(socket.sent).toHaveLength(0)
})
