// Builds the Windows app for Remote Desktop (../client-app) and copies it to
// src-tauri/resources/, which the installer ships and the portal offers for
// download on its sign-in page. Runs before every build; does nothing when the
// copy is newer than every source file of the client app.

import { execSync } from "node:child_process"
import { copyFileSync, existsSync, mkdirSync, readdirSync, statSync } from "node:fs"
import path from "node:path"
import { fileURLToPath } from "node:url"

const here = path.dirname(fileURLToPath(import.meta.url))
const client = path.join(here, "..", "..", "client-app")
// On another system it is compiled for Windows with cargo-xwin, as the app is.
const cross = process.platform !== "win32"
const triple = "x86_64-pc-windows-msvc"
const output = process.env.CARGO_TARGET_DIR ? path.resolve(process.env.CARGO_TARGET_DIR) : path.join(client, "src-tauri", "target")
const built = path.join(output, cross ? triple : "", "release", "access-portal-client.exe")
const target = path.join(here, "..", "src-tauri", "resources", "AccessPortalClient.exe")

// The newest change among the client app's sources.
function newest(p) {
  const s = statSync(p)
  if (!s.isDirectory()) return s.mtimeMs
  return readdirSync(p)
    .filter((n) => !["node_modules", "dist", "target", "gen"].includes(n))
    .reduce((m, n) => Math.max(m, newest(path.join(p, n))), s.mtimeMs)
}

if (existsSync(target) && statSync(target).mtimeMs >= newest(client)) process.exit(0)

console.log("Building the Windows app for Remote Desktop…")
const run = (cmd) => execSync(cmd, { cwd: client, stdio: "inherit", env: { ...process.env, CARGO_TARGET_DIR: output } })
if (!existsSync(path.join(client, "node_modules"))) run("npm ci")
run(`npx tauri build --no-bundle${cross ? ` --runner cargo-xwin --target ${triple}` : ""}`)
mkdirSync(path.dirname(target), { recursive: true })
copyFileSync(built, target)
console.log(`Windows app ready (${(statSync(target).size / 1048576).toFixed(1)} MB)`)
