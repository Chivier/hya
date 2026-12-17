import catalog from "./operations.json"

type ApiOp = { method: string; path: string; operationId: string; streaming: boolean }
const apiList = catalog as ApiOp[]
export const operations = () => apiList.map((o) => `${o.method.padEnd(6)} ${o.path}  ${o.operationId}${o.streaming ? " [stream]" : ""}`).sort().join("\n")
export const apiOperationNames = apiList.map((o) => `${o.method} ${o.path}`)
