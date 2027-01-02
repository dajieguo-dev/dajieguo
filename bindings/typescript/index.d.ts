export const MAX_LINE_BYTES: number;
export const CLIENT_PROTOCOL_VERSION: Readonly<{ major: number; minor: number }>;

export function supportsProtocolVersion(
  host: { major: number; minor: number },
  required: { major: number; minor: number },
): boolean;

export interface ClientOptions {
  workspace: string;
  executable?: string;
  env?: Record<string, string>;
  timeoutMs?: number;
  cacheCapacity?: number;
  waitTimeoutMs?: number;
}

export interface Session {
  session_id: string;
  title: string;
  last_seq: string;
}

export interface SessionListPage {
  type: "sessions";
  sessions: Session[];
  next_cursor?: string;
}

export interface RunTarget {
  root_session_id: string;
  run_id: string;
  expected_revision: string;
}

export interface RunFinished {
  event: "run_finished";
  session_id: string;
  run_id: string;
  status: string;
  finish_reason?: string;
  text?: string;
  request_count?: number;
  model_reply_count?: number;
  model_request_count?: number;
  retry_count?: number;
  failed_request_count?: number;
  input_tokens?: number;
  output_tokens?: number;
  total_tokens?: number;
  cost?: number;
  currency?: string;
  restrictions?: string[];
  failure?: string;
}

export interface StreamEvent {
  event: string;
  category: "delta" | "tool" | "status" | "usage" | "result";
  kind: string;
  subscription_id?: string;
  session_id: string;
  run_id?: string;
  seq?: string;
  delta?: string;
  chunk?: string;
  status?: string;
  text?: string;
  call_id?: string;
  tool?: string;
  is_error?: boolean;
  input_tokens?: number;
  output_tokens?: number;
  total_tokens?: number;
  cost?: number;
  currency?: string;
  request_count?: number;
  model_reply_count?: number;
  model_request_count?: number;
  retry_count?: number;
  failed_request_count?: number;
  finish_reason?: string;
  restrictions?: string[];
  payload?: unknown;
  [key: string]: unknown;
}

export class DjgError extends Error {
  readonly code: string | number;
  readonly category: string;
}

export class TimeoutError extends DjgError {}
export class DisconnectedError extends DjgError {}
export { DisconnectedError as ConnectionClosedError };
export class ProtocolError extends DjgError {}

export class RpcError extends DjgError {
  readonly code: number;
  readonly rpcCode: number;
  readonly clientCode?: string;
  readonly data?: Record<string, unknown>;
  constructor(code: number, clientCode: string | undefined, message: string, data?: Record<string, unknown>);
}

export class ResultExpiredError extends RpcError {}
export class RunNotFoundError extends RpcError {}
export class TaskFailedError extends RpcError {
  readonly result?: RunFinished;
  constructor(
    code?: number,
    clientCode?: string | undefined,
    message?: string,
    data?: Record<string, unknown>,
    result?: RunFinished,
  );
}

export class EventSubscription implements AsyncIterable<StreamEvent>, AsyncIterator<StreamEvent> {
  readonly subscriptionId: string;
  readonly sessionId: string;
  readonly runId?: string;
  next(): Promise<IteratorResult<StreamEvent, undefined>>;
  return(): Promise<IteratorResult<StreamEvent, undefined>>;
  close(): Promise<void>;
  unsubscribe(): Promise<void>;
  [Symbol.asyncIterator](): AsyncIterator<StreamEvent>;
}

export interface StartRunOptions {
  idempotencyKey?: string;
  idempotency_key?: string;
  timeoutMs?: number;
}

export interface WaitRunOptions {
  timeoutMs?: number;
  raiseOnFailure?: boolean;
}

export class Client {
  private constructor();
  static connect(options: ClientOptions): Promise<Client>;
  static supportsProtocolVersion(
    host: { major: number; minor: number },
    required: { major: number; minor: number },
  ): boolean;
  get capabilities(): ReadonlySet<string>;
  ping(options?: { timeoutMs?: number } | number): Promise<boolean>;
  createSession(workspace?: string): Promise<Session>;
  listSessions(options?: { limit?: number; cursor?: string }): Promise<Session[]>;
  listSessions(limit?: number, cursor?: string): Promise<Session[]>;
  listSessionsPage(options?: { limit?: number; cursor?: string }): Promise<SessionListPage>;
  listSessionsPage(limit?: number, cursor?: string): Promise<SessionListPage>;
  iterSessions(options?: { limit?: number }): AsyncGenerator<Session, void>;
  resumeSession(sessionId: string): Promise<Session>;
  startRun(sessionId: string, text: string, options?: StartRunOptions | string): Promise<RunTarget>;
  cancelRun(target: RunTarget, options?: { timeoutMs?: number }): Promise<string>;
  runStatus(
    target: RunTarget | { session_id?: string; root_session_id?: string; run_id: string },
    options?: { timeoutMs?: number },
  ): Promise<RunFinished>;
  runStatus(runId: string, options?: { sessionId?: string; timeoutMs?: number }): Promise<RunFinished>;
  runResult(target: RunTarget, options?: { timeoutMs?: number }): Promise<RunFinished>;
  subscribeEvents(
    options: { sessionId: string; runId?: string },
  ): Promise<EventSubscription>;
  subscribeEvents(sessionId: string, options?: { runId?: string }): Promise<EventSubscription>;
  waitRun(target: RunTarget, options?: WaitRunOptions | number): Promise<RunFinished>;
  close(): Promise<void>;
}
