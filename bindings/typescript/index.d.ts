export const MAX_LINE_BYTES: number;
export const MAX_SUBSCRIPTION_BUFFER: number;
export const CLIENT_PROTOCOL_VERSION: Readonly<{ major: number; minor: number }>;

export function supportsProtocolVersion(
  host: { major: number; minor: number },
  required: { major: number; minor: number },
): boolean;
export function parseEventSeq(value: string | number | bigint): bigint | null;

export interface ClientOptions {
  workspace: string;
  executable?: string;
  env?: Record<string, string>;
  timeoutMs?: number;
  startupTimeoutMs?: number;
  initializeTimeoutMs?: number;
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

export interface ReplayWindow {
  count: number;
  truncated: boolean;
  first_seq?: string;
  next_after_seq?: string;
}

export interface StreamEvent {
  event: string;
  category: "delta" | "tool" | "status" | "usage" | "result" | "gap" | string;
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
  from_seq?: string;
  to_seq?: string;
  after_seq?: string;
  skipped?: number;
  reason?: string;
  interaction_id?: string;
  root_session_id?: string;
  policy_revision?: string;
  [key: string]: unknown;
}

export interface EventReadOptions {
  afterSeq?: string | number;
  after_seq?: string | number;
  cursor?: string;
  limit?: number;
  runId?: string;
  untilSeq?: string | number;
  maxPages?: number;
  timeoutMs?: number;
}

export interface EventReadPage {
  events: StreamEvent[];
  count: number;
  next_after_seq: string | null;
  watermark_seq?: string;
  first_seq?: string | null;
  truncated: boolean;
}

export class DjgError extends Error {
  readonly code: string | number;
  readonly category: string;
}

export class TimeoutError extends DjgError {
  phase?: "startup" | "initialize" | "request" | string;
  method?: string;
  waitedMs?: number;
  budgetMs?: number;
  childExited?: boolean;
  stderrTail?: string;
}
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

export interface SubscribeEventsOptions {
  sessionId: string;
  runId?: string;
  afterSeq?: string | number;
  after_seq?: string | number;
  replayLimit?: number;
  maxBuffer?: number;
}

export class EventSubscription implements AsyncIterable<StreamEvent>, AsyncIterator<StreamEvent> {
  readonly subscriptionId: string;
  readonly sessionId: string;
  readonly runId?: string;
  replay?: ReplayWindow;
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
  resolveApproval(
    params: {
      interactionId?: string;
      interaction_id?: string;
      callId?: string;
      call_id?: string;
      rootSessionId?: string;
      root_session_id?: string;
      policyRevision?: string | number;
      policy_revision?: string | number;
      decision?: "allow_once" | "deny" | Record<string, unknown>;
      feedback?: string;
    },
    options?: { timeoutMs?: number },
  ): Promise<string>;
  resolveQuestion(
    params: {
      interactionId?: string;
      interaction_id?: string;
      callId?: string;
      call_id?: string;
      rootSessionId?: string;
      root_session_id?: string;
      answers?: string[][] | null;
    },
    options?: { timeoutMs?: number },
  ): Promise<string>;
  runStatus(
    target: RunTarget | { session_id?: string; root_session_id?: string; run_id: string },
    options?: { timeoutMs?: number },
  ): Promise<RunFinished>;
  runStatus(runId: string, options?: { sessionId?: string; timeoutMs?: number }): Promise<RunFinished>;
  runResult(target: RunTarget, options?: { timeoutMs?: number }): Promise<RunFinished>;
  getTerminal(
    targetOrRunId: RunTarget | string,
    options?: { sessionId?: string; timeoutMs?: number } | number,
  ): Promise<RunFinished | null>;
  subscribeEvents(options: SubscribeEventsOptions): Promise<EventSubscription>;
  subscribeEvents(sessionId: string, options?: Omit<SubscribeEventsOptions, "sessionId">): Promise<EventSubscription>;
  readEventsPage(sessionId: string, options?: EventReadOptions): Promise<EventReadPage>;
  readEvents(sessionId: string, options?: EventReadOptions): Promise<StreamEvent[]>;
  waitRun(target: RunTarget, options?: WaitRunOptions | number): Promise<RunFinished>;
  close(): Promise<void>;
}
