import "./style.css"
import { invoke } from "@tauri-apps/api/core"
import { listen } from "@tauri-apps/api/event"

type App = { key: string; name: string }
type AppList = { user: string; apps: App[] }

const root = document.getElementById("root")!
const opening = new Set<string>()
const running = new Map<string, number>()
let list: AppList | null = null
let lastError = ""

const esc = (s: string) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!)
const message = (e: unknown) => (typeof e === "string" ? e : e instanceof Error ? e.message : "Something went wrong.")

// Each app keeps one colour, picked from its name, so it is easy to spot.
const COLOURS = ["#2453d6", "#0f7b6c", "#b4458c", "#c2620a", "#5b4bd6", "#1f7fae", "#7a8b18", "#c23b3b"]
const colour = (name: string) => COLOURS[[...name].reduce((h, c) => (h * 31 + c.charCodeAt(0)) >>> 0, 7) % COLOURS.length]

async function showSignIn(error = "") {
  const saved = await invoke<{ address: string; username: string }>("start")
  let needCode = false
  const draw = () => {
    root.innerHTML = `
      <h1>Access Portal</h1>
      <form>
        <label>Portal<input name="address" value="${esc(saved.address)}" placeholder="portal.example.com" spellcheck="false" autocomplete="off"></label>
        <label>Username<input name="username" value="${esc(saved.username)}" spellcheck="false" autocomplete="username"></label>
        <label>Password<input name="password" type="password" autocomplete="current-password"></label>
        ${needCode ? `<label>Two-step code<input name="code" inputmode="numeric" autocomplete="one-time-code" maxlength="8"></label>` : ""}
        <button class="primary" type="submit">Sign in</button>
        <p class="error" role="alert">${esc(error)}</p>
      </form>`
    const form = root.querySelector("form")!
    // Looked up in the page as it is now: draw() replaces the form.
    const field = (n: string) => root.querySelector<HTMLInputElement>(`[name=${n}]`)
    const first = needCode ? field("code") : !saved.address ? field("address") : !saved.username ? field("username") : field("password")
    first?.focus()
    form.addEventListener("submit", async (ev) => {
      ev.preventDefault()
      const button = form.querySelector<HTMLButtonElement>("button")!
      const values = Object.fromEntries(new FormData(form)) as Record<string, string>
      button.disabled = true
      button.textContent = "Signing in…"
      try {
        const answer = await invoke<{ code?: boolean; apps?: AppList }>("sign_in", {
          form: { address: values.address, username: values.username, password: values.password, code: values.code || null },
        })
        if (answer.code) {
          saved.address = values.address
          saved.username = values.username
          const password = values.password
          needCode = true
          error = ""
          draw()
          field("password")!.value = password
          return
        }
        list = answer.apps!
        lastError = ""
        showApps()
      } catch (e) {
        error = message(e)
        saved.address = values.address
        saved.username = values.username
        const code = needCode
        draw()
        if (code) field("password")!.value = values.password
      }
    })
  }
  draw()
}

function showApps() {
  if (!list) return
  const rows = list.apps.length
    ? list.apps
        .map((a) => {
          const state = opening.has(a.key) ? "Opening…" : running.has(a.key) ? "Open" : ""
          return `<button class="app" data-key="${esc(a.key)}" ${opening.has(a.key) ? "disabled" : ""}>
              <span class="mark" style="background:${colour(a.name)}">${esc([...a.name][0]?.toUpperCase() ?? "?")}</span>
              <span class="name">${esc(a.name)}</span>
              <span class="state">${state}</span>
            </button>`
        })
        .join("")
    : `<p class="empty">Nothing is assigned to you yet. Ask your administrator.</p>`
  root.innerHTML = `
    <div class="top"><h1>Your apps</h1><button class="link" id="out">Sign out</button></div>
    <p class="who">${esc(list.user)}</p>
    <div class="apps">${rows}</div>
    <p class="error" role="alert">${esc(lastError)}</p>`
  root.querySelector("#out")!.addEventListener("click", async () => {
    await invoke("sign_out")
    list = null
    showSignIn()
  })
  root.querySelectorAll<HTMLButtonElement>(".app").forEach((b) =>
    b.addEventListener("click", () => open(b.dataset.key!)),
  )
}

async function open(key: string) {
  opening.add(key)
  lastError = ""
  showApps()
  try {
    await invoke("open_app", { key })
    running.set(key, (running.get(key) ?? 0) + 1)
  } catch (e) {
    lastError = message(e)
    if (lastError === "Sign in again.") {
      opening.delete(key)
      list = null
      return showSignIn("Your sign-in has ended. Sign in again.")
    }
  }
  opening.delete(key)
  showApps()
}

listen<{ key: string; why: string | null }>("closed", ({ payload }) => {
  const n = (running.get(payload.key) ?? 1) - 1
  if (n > 0) running.set(payload.key, n)
  else running.delete(payload.key)
  if (payload.why) lastError = payload.why
  showApps()
})

showSignIn()
