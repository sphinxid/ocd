// Ranks a generated catalog of a few hundred tools through an upstream Code Mode package: `search(...)` queries
// (whole words, plurals, camelCase, partial words, namespaces, paging) and calls to unknown tools and namespaces
// (their "Did you mean" suggestions), then a second catalog of tools described in other scripts (2.5.1, #69020: CJK
// and Thai words from ICU's dictionaries, accents and other non-ASCII letters, NFC). Writes the catalogs and every
// program's result for tests/search_ranking.rs.
//
//   bun run search-cases.ts <opencode>/packages/codemode crates/oc-codemode/tests/fixtures/search-2.5.1.json
const [pkg, file] = process.argv.slice(2)
const { CodeMode, Namespace, Tool } = await import(`${pkg}/src/index.ts`)
const { Effect, Schema } = await import(Bun.resolveSync("effect", `${pkg}/src`))

let seed = 20261117
const random = () => {
  seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0
  return seed / 2 ** 32
}
const pick = <T>(items: ReadonlyArray<T>): T => items[Math.floor(random() * items.length)]!

const verbs = ["list", "get", "create", "update", "delete", "search", "describe", "archive", "send", "fetch", "sync"]
const nouns = [
  "issue", "issues", "user", "users", "label", "labels", "message", "messages", "channel", "schedule", "schedules",
  "repository", "pullRequest", "CronJob", "vm", "vms", "status", "statuses", "address", "settings", "policy",
  "policies", "branch", "box", "boxes", "quiz", "bus", "analysis", "terminal", "term", "user_group", "zones",
  "timezone", "document", "documents", "order", "orders", "invoice", "webhook", "secret", "IPAddress", "v2Endpoint",
]
const fillers = ["the", "a", "of", "in", "for", "every", "open", "all", "mailbox", "project", "workspace", "team"]
const params = ["id", "userId", "query", "page_size", "labelNames", "cursor", "owner", "repo", "body", "since", "dryRun"]
const style = (words: ReadonlyArray<string>) => {
  const kind = pick(["snake", "camel", "kebab", "snake"])
  if (kind === "snake") return words.join("_")
  if (kind === "kebab") return words.join("-")
  return words.map((word, i) => (i === 0 ? word : word[0]!.toUpperCase() + word.slice(1))).join("")
}

const namespaces = [
  { path: "github", description: "GitHub issues, pull requests and repositories" },
  { path: "slack", description: "Slack channels and messages" },
  { path: "gmail", description: undefined },
  { path: "k8s", description: "Kubernetes CronJob and pod management" },
  { path: "cloud", description: "Cloud virtual machines" },
  { path: "cloud.compute", description: "Compute instances (VMs)" },
  { path: "cloud.network", description: "Networks, zones and IP addresses" },
  { path: "jira", description: "Issue tracking" },
  { path: "MyService", description: "An internal service" },
  { path: "weird-name", description: "A server whose name is not an identifier" },
]

type Entry = { path: string; description: string; params: Array<string> }
const catalog: Array<Entry> = []
const seen = new Set<string>()
while (catalog.length < 400) {
  const ns = pick(namespaces).path
  const words = [pick(verbs), pick(nouns), ...(random() < 0.3 ? [pick(nouns)] : [])]
  const path = `${ns}.${style(words)}`
  if (seen.has(path) || namespaces.some((n) => n.path === path)) continue
  seen.add(path)
  const description = [pick(verbs), pick(fillers), pick(nouns), pick(fillers), pick(nouns)]
    .slice(0, 2 + Math.floor(random() * 4))
    .join(" ")
  const count = Math.floor(random() * 4)
  const names = [...new Set(Array.from({ length: count }, () => pick(params)))]
  catalog.push({ path, description: random() < 0.05 ? "" : description, params: names })
}

// The catalog as upstream tools, nested through Namespace.make for namespaces with metadata.
const tool = (entry: Entry) =>
  Tool.make({
    description: entry.description,
    input: Schema.Struct(Object.fromEntries(entry.params.map((name) => [name, Schema.String]))),
    output: Schema.String,
    execute: () => Effect.succeed("ok"),
  })
const tools: Record<string, unknown> = {}
for (const ns of namespaces) {
  const children: Record<string, unknown> = {}
  for (const entry of catalog)
    if (entry.path.startsWith(`${ns.path}.`) && !entry.path.slice(ns.path.length + 1).includes("."))
      children[entry.path.slice(ns.path.length + 1)] = tool(entry)
  tools[ns.path] = Namespace.make({ ...(ns.description === undefined ? {} : { description: ns.description }), tools: children })
}
const runtime = CodeMode.make({ tools, limits: { timeoutMs: 5000 } })

const programs: Array<string> = []
const search = (request: Record<string, unknown>) =>
  programs.push(
    `const r = search(${JSON.stringify(request)}); return { paths: r.items.map((item) => item.path), remaining: r.remaining, next: r.next }`,
  )
const queries = [
  "", "   ", "*", "list", "issues", "issue", "list issues", "users", "user groups", "listUsers", "list_user_groups",
  "CronJob", "cronjob", "cron job", "vms", "vm", "zones", "timezones", "schedu", "sched", "repo", "repos",
  "pull request", "pullRequest", "statuses", "status", "policies", "boxes", "quizzes", "buses", "analyses",
  "terminal", "term", "termi", "ip address", "IPAddress", "v2", "endpoint", "github issues", "slack message",
  "send the email", "archive thread", "delete secret", "webhooks", "invoice orders", "documents", "docum",
  "tools.github", "kubernetes", "compute instances", "networks", "internal", "identifier", "label names", "dryRun",
  "page size", "userId", "a", "the of in", "zzz", "Ünïcode", "K", "get-users", "weird-name",
]
for (const query of queries) search({ query })
for (let i = 0; i < 120; i++) {
  const words = Array.from({ length: 1 + Math.floor(random() * 3) }, () =>
    random() < 0.15 ? pick(nouns).slice(0, 4 + Math.floor(random() * 3)) : pick([...verbs, ...nouns, ...fillers]),
  )
  search({ query: words.join(" ") })
}
for (const ns of ["github", "slack", "cloud", "cloud.compute", "tools.k8s", "weird-name", "jira"])
  for (const query of ["list", "users", "", "vms issues"]) search({ query, namespace: ns })
for (const [offset, limit] of [[0, 3], [3, 3], [10, 25], [0, 1000]]) search({ query: "list users", offset, limit })
// Exact paths short-circuit ranking.
for (const entry of catalog.slice(0, 5)) search({ query: entry.path })
search({ query: `tools.${catalog[7]!.path}` })

// Unknown tools and namespaces.
const call = (expression: string) => programs.push(`return await ${expression}`)
for (const name of ["list_issue", "listIssues", "users", "nope", "schedules", "get_vm", "cronjob"])
  for (const ns of ["github", "slack", "k8s", "cloud", "cloud.compute"]) call(`tools.${ns}.${name}({})`)
for (const name of ["issues", "list", "sendMessage", "terminal", "zzz"]) call(`tools.${name}({})`)
for (const ns of ["github", "slack", "gmail", "cloud", "cloud.compute", "cloud.network", "jira", "MyService"])
  call(`tools.${ns}({})`)
call(`tools["weird-name"]({})`)
call(`tools.cloud["compute"]({})`)

const cases = []
for (const code of programs) {
  // Normalize the way the Rust side compares: a round trip through JSON text.
  const result = JSON.parse(JSON.stringify(await Effect.runPromise(runtime.execute(code))))
  cases.push({ code, result })
}

// Tools described in other scripts, in a runtime of their own so the catalog above ranks as before. Names stay
// ASCII; descriptions, namespace descriptions and parameter names carry the words.
const intlNamespaces = [
  { path: "notes", description: "笔记和记录" },
  { path: "docs", description: "Documents et fichiers partagés" },
  { path: "chat", description: "メッセージとチャンネル" },
  { path: "misc", description: undefined },
]
const intlCatalog: Array<Entry> = [
  { path: "notes.find", description: "搜索记录", params: [] },
  { path: "notes.create", description: "创建新的笔记", params: ["标题"] },
  { path: "notes.list_tags", description: "列出所有标签和分类", params: [] },
  { path: "notes.archive", description: "Archive notes", params: [] },
  { path: "docs.menu", description: "Lister le menu du café", params: [] },
  { path: "docs.resume", description: "Résumé des documents à réviser", params: ["résumé"] },
  { path: "docs.strasse", description: "Straße und Größe prüfen", params: [] },
  { path: "docs.uebersicht", description: "Übersicht über alle Aufgaben", params: [] },
  { path: "docs.nino", description: "El niño pidió más información", params: ["año"] },
  { path: "chat.send", description: "メッセージを送信する", params: [] },
  { path: "chat.history", description: "チャンネルの履歴を検索", params: [] },
  { path: "chat.korean", description: "한국어 메시지 보내기", params: [] },
  { path: "chat.russian", description: "Отправить сообщения в канал", params: [] },
  { path: "chat.greek", description: "Στείλε μηνύματα στον Σίσυφο", params: [] },
  { path: "misc.thai", description: "ภาษาไทยสำหรับทุกคน", params: [] },
  { path: "misc.arabic", description: "إرسال الرسائل إلى القناة", params: [] },
  { path: "misc.hebrew", description: "שלח הודעות לערוץ", params: [] },
  { path: "misc.hindi", description: "संदेश भेजें और खोजें", params: [] },
  { path: "misc.turkish", description: "İstanbul ve Iğdır şehirleri", params: [] },
  { path: "misc.kelvin", description: "Temperature in \u212A and °C", params: [] },
  { path: "misc.digits", description: "Ölçüm ١٢٣ and x² values", params: [] },
  { path: "misc.emoji", description: "Party 🎉 planner for teams", params: [] },
  { path: "misc.decomposed", description: "Cafe\u0301 au lait and nai\u0308ve users", params: [] },
  { path: "misc.mixed", description: "listÜsers and getÉtat in mixedCase", params: ["userÄge"] },
  { path: "misc.plain", description: "List plain users", params: ["userId"] },
]
const intlTools: Record<string, unknown> = {}
for (const ns of intlNamespaces) {
  const children: Record<string, unknown> = {}
  for (const entry of intlCatalog)
    if (entry.path.startsWith(`${ns.path}.`)) children[entry.path.slice(ns.path.length + 1)] = tool(entry)
  intlTools[ns.path] = Namespace.make({ ...(ns.description === undefined ? {} : { description: ns.description }), tools: children })
}
const intlRuntime = CodeMode.make({ tools: intlTools, limits: { timeoutMs: 5000 } })
const intlQueries = [
  "记录", "搜索", "搜索记录", "笔记", "标签", "创建", "新的", "履歴", "検索", "メッセージ", "チャンネル", "送信",
  "한국어", "메시지", "café", "cafe\u0301", "CAFÉ", "cafe", "menu", "résumé", "resume", "RÉSUMÉ", "straße",
  "STRASSE", "größe", "übersicht", "uebersicht", "niño", "año", "información", "сообщения", "сообщение",
  "СООБЩЕНИЯ", "канал", "Σίσυφο", "σίσυφο", "ΣΊΣΥΦΟ", "μηνύματα", "ภาษาไทย", "ไทย", "ภาษา", "ทุกคน", "الرسائل",
  "القناة", "הודעות", "संदेश", "खोजें", "İstanbul", "istanbul", "ıgdır", "Iğdır", "\u212A", "k", "°c", "١٢٣",
  "x²", "x2", "🎉", "party", "naïve", "nai\u0308ve", "listÜsers", "üsers", "getÉtat", "état", "userÄge", "äge",
  "list users", "users 记录", "notes 笔记", "文書", "e\u0301", "partagés", "fichiers", "documents",
]
const intlPrograms: Array<string> = []
for (const query of intlQueries)
  intlPrograms.push(
    `const r = search(${JSON.stringify({ query })}); return { paths: r.items.map((item) => item.path), remaining: r.remaining, next: r.next }`,
  )
for (const ns of ["notes", "docs", "chat", "misc"])
  intlPrograms.push(`const r = search(${JSON.stringify({ query: "记录 café сообщения", namespace: ns })}); return r.items.map((item) => item.path)`)
const intlCases = []
for (const code of intlPrograms) {
  const result = JSON.parse(JSON.stringify(await Effect.runPromise(intlRuntime.execute(code))))
  intlCases.push({ code, result })
}
const intl = { namespaces: intlNamespaces, catalog: intlCatalog, cases: intlCases }
await Bun.write(file, JSON.stringify({ namespaces, catalog, cases, intl }, null, 1) + "\n")
console.log(`${catalog.length} tools, ${cases.length} cases; ${intlCatalog.length} non-ASCII tools, ${intlCases.length} cases`)
