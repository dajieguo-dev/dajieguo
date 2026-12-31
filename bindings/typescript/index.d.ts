export interface ClientOptions {
  workspace: string;
  executable?: string;
  env?: Record<string, string>;
  timeoutMs?: number;
}

export interface Session {
  session_id: string;
  title: string;
  last_seq: string;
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
}

export class RpcError extends Error {
  readonly code: number;
  readonly clientCode?: string;
  constructor(code: number, clientCode: string | undefined, message: string);
}

export class Client {
  private constructor();
  static connect(options: ClientOptions): Promise<Client>;
  get capabilities(): ReadonlySet<string>;
  ping(): Promise<boolean>;
  createSession(workspace?: string): Promise<Session>;
  listSessions(): Promise<Session[]>;
  resumeSession(sessionId: string): Promise<Session>;
  startRun(sessionId: string, text: string): Promise<RunTarget>;
  cancelRun(target: RunTarget): Promise<string>;
  waitRun(target: RunTarget, options?: { timeoutMs?: number }): Promise<RunFinished>;
  close(): Promise<void>;
}
