import { batch } from "solid-js"
import { HttpError, type HyaClient, type Interaction } from "../client"
import { extensionManager } from "../extensions/manager"
import { questionsOf, requiredQuestionOptions, respondBody, type AppState, type AppStore, type PromptChoice, type StartupInput } from "../state/store"

export const readOnlyStatus = "Read-only: this is a subagent's session · send mail to steer this subagent · Esc returns to the parent", revertReadOnlyStatus = readOnlyStatus

export async function answerPrompt({ store, client }: { store: AppStore; client: HyaClient }, interaction: Interaction, choice: PromptChoice) {
  const t = interaction.title, decided = choice.kind === "group" ? (choice.response.decision === "PERMISSION_GROUP_DECISION_DENY_GROUP" ? `Denied group · ${t}` : choice.response.decision === "PERMISSION_GROUP_DECISION_SPLIT_INDIVIDUAL" ? `Reviewing individually · ${t}` : `Allowed · ${choice.response.scope.slice(15).toLowerCase()} · ${t}`) : choice.kind === "allowOnce" ? `Allowed once · ${t}` : choice.kind === "allowAlways" ? `Always allowed · ${t}` : choice.kind === "deny" ? `Denied · ${t}` : choice.kind === "answer" ? `Answered · ${choice.answer}` : choice.kind === "reject" ? "Rejected the question" : "Type the answer in the input · Enter sends it"
  const id = interaction.id, prior = store.state.questionAnswers[id] ?? []
  if (choice.kind === "answer") {
    const questions = questionsOf(interaction), required = requiredQuestionOptions(questions[prior.length])
    if (required.length && !required.includes(choice.answer)) {
      store.set("status", "Choose one of the listed options")
      return
    }
    if (prior.length + 1 < questions.length) {
      batch(() => {
        store.set("questionAnswers", { ...store.state.questionAnswers, [id]: [...prior, choice.answer] })
        if (store.state.promptSelection?.id === id) store.set("promptSelection", undefined)
        store.set("status", `Answered ${prior.length + 1} of ${questions.length} · ${choice.answer}`)
      })
      return
    }
  }
  const body = respondBody(choice, prior)
  if (!body) { store.set("status", decided); return }
  if (!store.beginInteractionResponse(id)) return
  try {
    const useDrain = Boolean(client.drainUrl && interaction.session && store.inSelectedTree(interaction.session))
    const r = await client.respondInteraction(id, body, useDrain ? { drain: true } : undefined)
    store.resolveInteraction(id)
    store.set("status", r.applied === false ? `Already answered elsewhere · ${t}` : decided)
  } catch (e) {
    const restartQuestion = choice.kind === "answer" && prior.length > 0 && e instanceof HttpError && e.status === 400
    store.unresolveInteraction(interaction, restartQuestion)
    store.set("status", `Answer failed: ${String(e)}${restartQuestion ? " · Start again at question 1" : ""}`)
    await store.refreshInteractions(client.listInteractions).catch(() => undefined)
  }
}

export async function pagePromptMembers({ store, client }: { store: AppStore; client: HyaClient }, id: string, action: "toggle" | "next") {
  const prev = store.state.promptMemberPage, page = prev?.id === id ? prev : undefined
  if (action === "toggle" && page) { store.set("promptMemberPage", undefined); return }
  if (page && (page.loading || !page.next)) return
  const offset = page ? page.offset + page.members.length : 0; store.set("promptMemberPage", { id, members: page?.members ?? [], offset: page?.offset ?? 0, loading: true })
  const req = store.state.promptMemberPage
  const inter = store.state.interactions.find((i) => i.id === id)
  const useDrain = Boolean(client.drainUrl && inter?.session && store.inSelectedTree(inter.session))
  try { const res = await client.listInteractionMembers(id, 5, page?.next, useDrain ? { drain: true } : undefined); if (store.state.promptMemberPage === req) store.set("promptMemberPage", { id, offset, members: res.members ?? [], next: res.page?.nextCursor, loading: false }) }
  catch (e) { if (store.state.promptMemberPage === req) { store.set("promptMemberPage", page); store.set("status", `Could not list group members: ${String(e)}`) } }
}

export const startupInput = (state: AppState, localNames: readonly string[] = []): StartupInput => { const cat = extensionManager.catalogStatus(); return { notices: state.startupNotices, ...(state.ready ? { skills: state.skills, skillDiagnostics: state.skillDiagnostics, commands: state.backendCommands, commandDiagnostics: state.commandDiagnostics, shadowedCommands: state.backendCommands.filter((c) => (c.scope === "project" || c.scope === "user") && localNames.includes(`/${c.name}`)), ...(state.contextFiles ? { contextFiles: state.contextFiles } : {}) } : {}), ...(state.startupReady ? { mcp: state.mcpServers, bundles: state.bundles } : {}), ...(cat.loaded ? { extensions: extensionManager.list() } : {}), ...(cat.error ? { extensionsError: cat.error } : {}) } }
