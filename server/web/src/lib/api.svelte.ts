// grpc-web client of the LAPAS API (served by `lapas serve` next to the web interface). Every call carries the web
// password, kept for the browser tab's lifetime.
import { Code, ConnectError, createClient, type Interceptor } from '@connectrpc/connect'
import { createGrpcWebTransport } from '@connectrpc/connect-web'
import { Lapas } from '../gen/lapas_pb'

const KEY = 'lapas-password'

export const session = $state({ password: sessionStorage.getItem(KEY) })

export function setPassword(password: string | null) {
  if (password) sessionStorage.setItem(KEY, password)
  else sessionStorage.removeItem(KEY)
  session.password = password
}

const auth: Interceptor = (next) => async (req) => {
  if (session.password) req.header.set('authorization', `Bearer ${session.password}`)
  try {
    return await next(req)
  } catch (e) {
    // the password was changed in lapas.toml
    if (ConnectError.from(e).code === Code.Unauthenticated) setPassword(null)
    throw e
  }
}

export const api = createClient(Lapas, createGrpcWebTransport({ baseUrl: '/', interceptors: [auth] }))

export function message(e: unknown): string {
  return ConnectError.from(e).rawMessage
}
