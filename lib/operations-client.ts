export type OperationTerminalStatus =
  | "complete"
  | "rejected"
  | "failed"
  | "rolled_back"
  | "cancelled";

export type OperationStatus =
  | "queued"
  | "running"
  | "rolling_back"
  | "recovery_needed"
  | OperationTerminalStatus;

export interface OperationErrorPayload {
  http_status: number;
  code: string;
  message: string;
  path?: string | null;
  vid?: string | null;
  conflicting_op_id?: string | null;
  retryable: boolean;
}

export interface OperationPollResponse<TResult = unknown, TRaw = unknown> {
  id: string;
  action: string;
  status: OperationStatus;
  phase?: string;
  completed?: number;
  total?: number;
  result?: TResult;
  error?: OperationErrorPayload;
  raw?: TRaw;
}

export interface PreviewResponse<TSummary = unknown> {
  preview_id: string;
  action: string;
  expires_at: number;
  summary: TSummary;
  scope: { vids: string[]; people: string[]; paths: string[] };
}

export const POLL_TERMINAL_STATUSES = [
  "complete",
  "rejected",
  "failed",
  "rolled_back",
  "cancelled",
  "recovery_needed",
] as const;

export const isPollTerminal = (
  s: OperationStatus | string | null | undefined,
): boolean =>
  s === "complete" ||
  s === "rejected" ||
  s === "failed" ||
  s === "rolled_back" ||
  s === "cancelled" ||
  s === "recovery_needed";

export type FetchLike = (
  input: string | URL | Request,
  init?: RequestInit,
) => Promise<Response>;

export type SleepLike = (ms: number, signal?: AbortSignal) => Promise<void>;

export function generateOperationId(): string {
  if (
    typeof crypto !== "undefined" &&
    typeof crypto.randomUUID === "function"
  ) {
    return crypto.randomUUID();
  }
  if (
    typeof crypto !== "undefined" &&
    typeof crypto.getRandomValues === "function"
  ) {
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    const hex = [...bytes]
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("");
    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
  }
  return "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".replace(/[xy]/g, (c) => {
    const r = (Math.random() * 16) | 0;
    const v = c === "x" ? r : (r & 0x3) | 0x8;
    return v.toString(16);
  });
}

export function computeBackoffDelayMs(
  attempt: number,
  baseMs = 500,
  maxMs = 5000,
): number {
  const safeAttempt = Math.max(1, Math.floor(attempt));
  const raw = baseMs * 2 ** (safeAttempt - 1);
  return Math.min(maxMs, Math.max(0, raw));
}

function makeAbortError(): Error {
  const err = new Error("The operation was aborted");
  err.name = "AbortError";
  return err;
}

export function waitWithSignal(ms: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) {
    return Promise.reject(makeAbortError());
  }
  if (ms <= 0) {
    return Promise.resolve();
  }
  return new Promise((resolve, reject) => {
    let settled = false;
    const onAbort = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      reject(makeAbortError());
    };
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function nonEmptyString(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0
    ? value
    : undefined;
}

function defaultCodeForHttpStatus(status: number): string {
  if (status === 404) return "not_found";
  if (status === 409) return "conflict";
  if (status === 0) return "network_error";
  if (status >= 500) return "server_error";
  return "operation_failed";
}

export function extractOperationError(
  payload: unknown,
  fallbackHttpStatus = 500,
  fallbackMessage = "操作失败",
): OperationErrorPayload {
  const obj = isPlainObject(payload) ? payload : {};
  const resultObj = isPlainObject(obj.result) ? obj.result : undefined;
  const failureObj = isPlainObject(obj.failure) ? obj.failure : undefined;
  const structured = isPlainObject(obj.operation_error)
    ? obj.operation_error
    : isPlainObject(obj.error)
      ? obj.error
      : isPlainObject(resultObj?.error)
        ? (resultObj.error as Record<string, unknown>)
        : nonEmptyString(obj.message) && nonEmptyString(obj.code)
          ? obj
          : undefined;

  const rawHttpStatus =
    typeof structured?.http_status === "number" &&
    Number.isFinite(structured.http_status)
      ? structured.http_status
      : typeof structured?.status === "number" &&
          Number.isFinite(structured.status)
        ? structured.status
        : typeof obj.http_status === "number" &&
            Number.isFinite(obj.http_status)
          ? obj.http_status
          : typeof obj.status === "number" && Number.isFinite(obj.status)
            ? obj.status
            : fallbackHttpStatus;

  const code =
    nonEmptyString(structured?.code) ??
    nonEmptyString(failureObj?.code) ??
    nonEmptyString(obj.code) ??
    defaultCodeForHttpStatus(rawHttpStatus);

  const flatError = typeof obj.error === "string" ? nonEmptyString(obj.error) : undefined;
  const message =
    nonEmptyString(structured?.message) ??
    nonEmptyString(structured?.error) ??
    flatError ??
    nonEmptyString(failureObj?.error) ??
    nonEmptyString(obj.message) ??
    fallbackMessage;

  const path =
    nonEmptyString(structured?.path) ??
    nonEmptyString(failureObj?.path) ??
    nonEmptyString(obj.path) ??
    null;

  const vid =
    nonEmptyString(structured?.vid) ?? nonEmptyString(obj.vid) ?? null;

  const conflicting_op_id =
    nonEmptyString(structured?.conflicting_op_id) ??
    nonEmptyString(obj.conflicting_op_id) ??
    null;

  const retryable =
    typeof structured?.retryable === "boolean"
      ? structured.retryable
      : typeof obj.retryable === "boolean"
        ? obj.retryable
        : rawHttpStatus === 0 || rawHttpStatus === 429 || rawHttpStatus >= 500;

  return {
    http_status: rawHttpStatus,
    code,
    message,
    path,
    vid,
    conflicting_op_id,
    retryable,
  };
}

export class OperationClientError extends Error {
  readonly http_status: number;
  readonly status: number;
  readonly code: string;
  readonly path: string | null;
  readonly vid: string | null;
  readonly conflicting_op_id: string | null;
  readonly retryable: boolean;
  readonly resultUnknown: boolean;
  readonly operationError: OperationErrorPayload;

  constructor(
    error: OperationErrorPayload,
    options?: { resultUnknown?: boolean },
  ) {
    super(error.message);
    this.name = "OperationClientError";
    this.http_status = error.http_status;
    this.status = error.http_status;
    this.code = error.code;
    this.path = error.path ?? null;
    this.vid = error.vid ?? null;
    this.conflicting_op_id = error.conflicting_op_id ?? null;
    this.retryable = error.retryable;
    this.resultUnknown =
      options?.resultUnknown ??
      (error.http_status === 0 || error.http_status >= 500);
    this.operationError = error;
  }
}

export interface SubmitOperationOptions<TResult = unknown> {
  url: string;
  opId?: string;
  body:
    | Record<string, unknown>
    | ((opId: string) => Record<string, unknown>);
  opIdField?: "op_id" | "operation_id" | "id";
  headers?: HeadersInit;
  signal?: AbortSignal;
  maxRetries?: number;
  baseBackoffMs?: number;
  maxBackoffMs?: number;
  isAccepted?: (status: number, data: unknown) => boolean;
  extractAcceptedId?: (data: unknown, fallbackOpId: string) => string;
  fetchImpl?: FetchLike;
  sleepImpl?: SleepLike;
}

export type SubmitOperationOutcome<TResult = unknown> =
  | {
      kind: "accepted";
      opId: string;
      status: "queued" | "running";
      raw: unknown;
    }
  | {
      kind: "complete";
      opId: string;
      status: number;
      result: TResult;
    };

function isAcceptedPayload(data: unknown): boolean {
  if (!isPlainObject(data)) return false;
  return data.accepted === true && !("ok" in data);
}

function isAbortError(error: unknown, signal?: AbortSignal): boolean {
  if (signal?.aborted) return true;
  return error instanceof Error && error.name === "AbortError";
}

export async function submitOperation<TResult = unknown>(
  options: SubmitOperationOptions<TResult>,
): Promise<SubmitOperationOutcome<TResult>> {
  const fetchImpl = options.fetchImpl ?? fetch;
  const sleepImpl = options.sleepImpl ?? waitWithSignal;
  const opIdField = options.opIdField ?? "op_id";
  const maxRetries = Math.max(0, options.maxRetries ?? 2);
  const baseBackoffMs = options.baseBackoffMs ?? 500;
  const maxBackoffMs = options.maxBackoffMs ?? 5000;
  const isAccepted =
    options.isAccepted ??
    ((status: number, data: unknown) =>
      status === 202 ||
      (status >= 200 && status < 300 && isAcceptedPayload(data)));

  const bodyProvidedId =
    typeof options.body === "object" && options.body !== null
      ? nonEmptyString(options.body[opIdField])
      : undefined;
  const opId = options.opId || bodyProvidedId || generateOperationId();

  const payloadObject =
    typeof options.body === "function"
      ? options.body(opId)
      : {
          ...options.body,
          [opIdField]: nonEmptyString(options.body[opIdField]) ?? opId,
        };
  const serializedBody = JSON.stringify(payloadObject);

  const headers = new Headers(options.headers);
  if (!headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }

  for (let attempt = 0; attempt <= maxRetries; attempt++) {
    if (options.signal?.aborted) {
      throw makeAbortError();
    }

    let response: Response;
    try {
      response = await fetchImpl(options.url, {
        method: "POST",
        headers,
        body: serializedBody,
        cache: "no-store",
        signal: options.signal,
      });
    } catch (error) {
      if (isAbortError(error, options.signal)) {
        throw error;
      }
      const message =
        error instanceof Error &&
        nonEmptyString(error.message) &&
        !(error instanceof TypeError)
          ? error.message
          : "连接中断，操作结果尚未确认，请稍后核对原操作编号";
      const clientError = new OperationClientError(
        {
          http_status: 0,
          code: "network_error",
          message,
          path: null,
          vid: null,
          conflicting_op_id: null,
          retryable: true,
        },
        { resultUnknown: true },
      );
      if (attempt < maxRetries) {
        const delayMs = computeBackoffDelayMs(
          attempt + 1,
          baseBackoffMs,
          maxBackoffMs,
        );
        await sleepImpl(delayMs, options.signal);
        continue;
      }
      throw clientError;
    }

    const data = await response.json().catch(() => null);

    if (!response.ok) {
      const opErr = extractOperationError(
        data,
        response.status,
        `请求失败（${response.status}）`,
      );
      if (response.status >= 400 && response.status < 500) {
        throw new OperationClientError(opErr, { resultUnknown: false });
      }
      const retryable5xx =
        (response.status === 502 ||
          response.status === 503 ||
          response.status === 504) &&
        opErr.retryable !== false;
      const clientError = new OperationClientError(opErr, {
        resultUnknown: true,
      });
      if (retryable5xx && attempt < maxRetries) {
        const delayMs = computeBackoffDelayMs(
          attempt + 1,
          baseBackoffMs,
          maxBackoffMs,
        );
        await sleepImpl(delayMs, options.signal);
        continue;
      }
      throw clientError;
    }

    if (isAccepted(response.status, data)) {
      const dataObj = isPlainObject(data) ? data : undefined;
      const resolvedOpId = options.extractAcceptedId
        ? options.extractAcceptedId(data, opId)
        : (nonEmptyString(dataObj?.id) ?? opId);
      const rawStatus = nonEmptyString(dataObj?.status);
      return {
        kind: "accepted",
        opId: resolvedOpId,
        status: rawStatus === "running" ? "running" : "queued",
        raw: data,
      };
    }

    return {
      kind: "complete",
      opId,
      status: response.status,
      result: data as TResult,
    };
  }

  throw new OperationClientError(
    {
      http_status: 0,
      code: "network_error",
      message: "连接中断，操作结果尚未确认",
      path: null,
      vid: null,
      conflicting_op_id: null,
      retryable: true,
    },
    { resultUnknown: true },
  );
}

export interface PollParseContext {
  opId: string;
  action?: string;
}

export type PollResponseParser<TResult = unknown, TRaw = unknown> = (
  raw: TRaw,
  context: PollParseContext,
) => OperationPollResponse<TResult, TRaw> | null;

export interface PollOperationOptions<TResult = unknown, TRaw = unknown> {
  url: string | ((opId: string) => string);
  opId: string;
  action?: string;
  headers?: HeadersInit;
  signal?: AbortSignal;
  initialDelayMs?: number;
  intervalMs?: number;
  maxTransientErrors?: number;
  baseBackoffMs?: number;
  maxBackoffMs?: number;
  parseResponse?: PollResponseParser<TResult, TRaw>;
  onProgress?: (response: OperationPollResponse<TResult, TRaw>) => void;
  onTransientError?: (
    error: OperationClientError,
    attempt: number,
    delayMs: number,
  ) => void;
  fetchImpl?: FetchLike;
  sleepImpl?: SleepLike;
}

export type PollOperationOutcome<TResult = unknown, TRaw = unknown> =
  | {
      kind: "terminal";
      response: OperationPollResponse<TResult, TRaw>;
    }
  | {
      kind: "not_found";
      opId: string;
      error: OperationErrorPayload;
    };

function normalizeOperationStatus(rawStatus: unknown): OperationStatus {
  if (typeof rawStatus !== "string") return "running";
  if (rawStatus === "complete" || rawStatus === "partial") return "complete";
  if (rawStatus === "rejected") return "rejected";
  if (rawStatus === "failed" || rawStatus === "error") return "failed";
  if (rawStatus === "rolled_back") return "rolled_back";
  if (rawStatus === "cancelled") return "cancelled";
  if (rawStatus === "recovery_needed") return "recovery_needed";
  if (rawStatus === "rolling_back") return "rolling_back";
  if (rawStatus === "queued" || rawStatus === "not_started" || rawStatus === "preview") {
    return "queued";
  }
  return "running";
}

export function parseDefaultPollResponse<
  TResult = unknown,
  TRaw = Record<string, unknown>,
>(
  raw: TRaw,
  context: PollParseContext,
): OperationPollResponse<TResult, TRaw> | null {
  if (!isPlainObject(raw)) return null;
  const status = normalizeOperationStatus(raw.status);
  const hasErrorInfo =
    isPlainObject(raw.operation_error) ||
    isPlainObject(raw.error) ||
    typeof raw.error === "string" ||
    isPlainObject(raw.failure) ||
    (isPollTerminal(status) && status !== "complete");

  const error = hasErrorInfo
    ? extractOperationError(
        raw,
        status === "rejected" ? 409 : 500,
        status === "rejected" ? "操作未通过预检" : "操作未完成",
      )
    : undefined;

  return {
    id: nonEmptyString(raw.id) ?? context.opId,
    action: nonEmptyString(raw.action) ?? context.action ?? "",
    status,
    phase: nonEmptyString(raw.phase),
    completed: typeof raw.completed === "number" ? raw.completed : undefined,
    total: typeof raw.total === "number" ? raw.total : undefined,
    result: raw.result as TResult | undefined,
    ...(error ? { error } : {}),
    raw,
  };
}

export interface ArchiveProgressJobLike {
  id?: string;
  kind?: string;
  status?: string;
  stage?: string;
  done?: number | null;
  total?: number | null;
  error?: string;
  operation_error?: OperationErrorPayload;
}

export interface ArchiveProgressPayload<
  TJob extends ArchiveProgressJobLike = ArchiveProgressJobLike,
  TResult = unknown,
> {
  job: TJob | null;
  result?: TResult | null;
  error?: unknown;
}

export function parseArchiveProgressResponse<
  TResult = unknown,
  TJob extends ArchiveProgressJobLike = ArchiveProgressJobLike,
>(
  raw: ArchiveProgressPayload<TJob, TResult> | null | undefined,
  context: PollParseContext,
): OperationPollResponse<TResult, ArchiveProgressPayload<TJob, TResult>> | null {
  if (!isPlainObject(raw)) return null;
  const job = isPlainObject(raw.job) ? (raw.job as TJob) : null;
  const result = raw.result !== undefined && raw.result !== null ? raw.result : undefined;
  if (!job && result === undefined) {
    return null;
  }

  const resultObj = isPlainObject(result) ? result : undefined;
  let status: OperationStatus;
  if (job?.status === "rejected" || resultObj?.rejected === true) {
    status = "rejected";
  } else if (resultObj !== undefined) {
    if (resultObj.recovery_needed === true || job?.status === "recovery_needed") {
      status = "recovery_needed";
    } else if (resultObj.rolled_back === true || job?.status === "rolled_back") {
      status = "rolled_back";
    } else if (job?.status === "cancelled") {
      status = "cancelled";
    } else if (
      (job?.status === "error" || job?.status === "failed") &&
      resultObj.ok !== true
    ) {
      status = "failed";
    } else {
      status = "complete";
    }
  } else {
    status = normalizeOperationStatus(job?.status);
  }

  const firstResultError =
    Array.isArray(resultObj?.errors) && typeof resultObj.errors[0] === "string"
      ? resultObj.errors[0]
      : undefined;

  const structuredCandidate = isPlainObject(raw.error)
    ? raw.error
    : isPlainObject(job?.operation_error)
      ? job.operation_error
      : isPlainObject(resultObj?.error)
        ? resultObj.error
        : undefined;

  const stringErrorCandidate =
    (typeof raw.error === "string" ? nonEmptyString(raw.error) : undefined) ??
    nonEmptyString(job?.error) ??
    firstResultError;

  const hasErrorInfo =
    structuredCandidate !== undefined ||
    stringErrorCandidate !== undefined ||
    (isPollTerminal(status) && status !== "complete");

  const error = hasErrorInfo
    ? extractOperationError(
        {
          operation_error: structuredCandidate,
          error: stringErrorCandidate,
        },
        status === "rejected" ? 409 : 500,
        status === "rejected"
          ? "操作未通过预检"
          : status === "cancelled"
            ? "请求未开始，已停止受理"
            : "操作未完成",
      )
    : undefined;

  return {
    id: nonEmptyString(job?.id) ?? context.opId,
    action: nonEmptyString(job?.kind) ?? context.action ?? "archive",
    status,
    phase: nonEmptyString(job?.stage),
    completed: typeof job?.done === "number" ? job.done : undefined,
    total: typeof job?.total === "number" ? job.total : undefined,
    ...(result !== undefined ? { result } : {}),
    ...(error ? { error } : {}),
    raw: raw as ArchiveProgressPayload<TJob, TResult>,
  };
}

export interface PersonBatchProgressLike<TResult = unknown> {
  id?: string;
  status?: string;
  completed?: string[];
  remaining?: string[];
  active_person?: string;
  error?: string;
  recovery_needed?: boolean;
  operation_error?: OperationErrorPayload;
  result?: TResult;
}

export function parsePersonBatchProgressResponse<
  TResult = unknown,
  TRaw extends PersonBatchProgressLike<TResult> = PersonBatchProgressLike<TResult>,
>(
  raw: TRaw | null | undefined,
  context: PollParseContext,
): OperationPollResponse<TResult, TRaw> | null {
  if (!isPlainObject(raw)) return null;
  const status = normalizeOperationStatus(raw.status);
  const completedCount = Array.isArray(raw.completed)
    ? raw.completed.length
    : undefined;
  const remainingCount = Array.isArray(raw.remaining)
    ? raw.remaining.length
    : undefined;
  const totalCount =
    completedCount !== undefined && remainingCount !== undefined
      ? completedCount + remainingCount
      : undefined;

  const hasErrorInfo =
    isPlainObject(raw.operation_error) ||
    nonEmptyString(raw.error) !== undefined ||
    (isPollTerminal(status) && status !== "complete");

  const error = hasErrorInfo
    ? extractOperationError(
        raw,
        status === "rejected" ? 409 : 500,
        status === "rejected" ? "批次操作未通过预检" : "批次操作未完成",
      )
    : undefined;

  return {
    id: nonEmptyString(raw.id) ?? context.opId,
    action: context.action ?? "person-batch",
    status,
    phase: nonEmptyString(raw.active_person),
    completed: completedCount,
    total: totalCount,
    result: raw.result as TResult | undefined,
    ...(error ? { error } : {}),
    raw,
  };
}

export async function pollOperation<TResult = unknown, TRaw = unknown>(
  options: PollOperationOptions<TResult, TRaw>,
): Promise<PollOperationOutcome<TResult, TRaw>> {
  const fetchImpl = options.fetchImpl ?? fetch;
  const sleepImpl = options.sleepImpl ?? waitWithSignal;
  const initialDelayMs = Math.max(0, options.initialDelayMs ?? 0);
  const intervalMs = Math.max(0, options.intervalMs ?? 1000);
  const maxTransientErrors = Math.max(1, options.maxTransientErrors ?? 5);
  const baseBackoffMs = options.baseBackoffMs ?? 500;
  const maxBackoffMs = options.maxBackoffMs ?? 5000;
  const parseResponse =
    options.parseResponse ??
    (parseDefaultPollResponse as unknown as PollResponseParser<TResult, TRaw>);

  const targetUrl =
    typeof options.url === "function" ? options.url(options.opId) : options.url;
  const headers = new Headers(options.headers);
  if (!headers.has("Content-Type")) {
    headers.set("Content-Type", "application/json");
  }

  if (initialDelayMs > 0) {
    await sleepImpl(initialDelayMs, options.signal);
  }

  let transientErrors = 0;

  while (true) {
    if (options.signal?.aborted) {
      throw makeAbortError();
    }

    let response: Response;
    try {
      response = await fetchImpl(targetUrl, {
        method: "GET",
        headers,
        cache: "no-store",
        signal: options.signal,
      });
    } catch (error) {
      if (isAbortError(error, options.signal)) {
        throw error;
      }
      transientErrors++;
      const message =
        error instanceof Error &&
        nonEmptyString(error.message) &&
        !(error instanceof TypeError)
          ? error.message
          : "状态查询连接中断";
      const clientError = new OperationClientError(
        {
          http_status: 0,
          code: "network_error",
          message,
          path: null,
          vid: null,
          conflicting_op_id: null,
          retryable: true,
        },
        { resultUnknown: true },
      );
      if (transientErrors >= maxTransientErrors) {
        throw clientError;
      }
      const delayMs = computeBackoffDelayMs(
        transientErrors,
        baseBackoffMs,
        maxBackoffMs,
      );
      options.onTransientError?.(clientError, transientErrors, delayMs);
      await sleepImpl(delayMs, options.signal);
      continue;
    }

    const data = await response.json().catch(() => null);

    if (response.status === 404) {
      return {
        kind: "not_found",
        opId: options.opId,
        error: extractOperationError(data, 404, "找不到操作记录"),
      };
    }

    if (!response.ok) {
      const opErr = extractOperationError(
        data,
        response.status,
        `状态查询失败（${response.status}）`,
      );
      if (response.status >= 400 && response.status < 500) {
        throw new OperationClientError(opErr, { resultUnknown: false });
      }
      transientErrors++;
      const clientError = new OperationClientError(opErr, {
        resultUnknown: true,
      });
      if (transientErrors >= maxTransientErrors) {
        throw clientError;
      }
      const delayMs = computeBackoffDelayMs(
        transientErrors,
        baseBackoffMs,
        maxBackoffMs,
      );
      options.onTransientError?.(clientError, transientErrors, delayMs);
      await sleepImpl(delayMs, options.signal);
      continue;
    }

    transientErrors = 0;

    const parsed = parseResponse(data as TRaw, {
      opId: options.opId,
      action: options.action,
    });

    if (parsed === null) {
      return {
        kind: "not_found",
        opId: options.opId,
        error: {
          http_status: 404,
          code: "not_found",
          message: "操作记录不存在或已结束",
          path: null,
          vid: null,
          conflicting_op_id: null,
          retryable: false,
        },
      };
    }

    if (isPollTerminal(parsed.status)) {
      return {
        kind: "terminal",
        response: parsed,
      };
    }

    options.onProgress?.(parsed);
    await sleepImpl(intervalMs, options.signal);
  }
}

export interface SubmitAndPollOperationOptions<
  TResult = unknown,
  TRaw = unknown,
> {
  submit: SubmitOperationOptions<TResult>;
  pollUrl: (opId: string) => string;
  action?: string;
  poll?: Omit<
    PollOperationOptions<TResult, TRaw>,
    "url" | "opId" | "action" | "signal" | "fetchImpl" | "sleepImpl"
  >;
  onAccepted?: (
    accepted: Extract<SubmitOperationOutcome<TResult>, { kind: "accepted" }>,
  ) => void;
}

export type SubmitAndPollOperationOutcome<
  TResult = unknown,
  TRaw = unknown,
> =
  | {
      kind: "complete";
      opId: string;
      status: number;
      result: TResult;
    }
  | {
      kind: "terminal";
      opId: string;
      response: OperationPollResponse<TResult, TRaw>;
    }
  | {
      kind: "not_found";
      opId: string;
      error: OperationErrorPayload;
    };

export async function submitAndPollOperation<
  TResult = unknown,
  TRaw = unknown,
>(
  options: SubmitAndPollOperationOptions<TResult, TRaw>,
): Promise<SubmitAndPollOperationOutcome<TResult, TRaw>> {
  const submitted = await submitOperation<TResult>(options.submit);
  if (submitted.kind === "complete") {
    return submitted;
  }

  options.onAccepted?.(submitted);

  const pollOutcome = await pollOperation<TResult, TRaw>({
    ...options.poll,
    url: options.pollUrl(submitted.opId),
    opId: submitted.opId,
    action: options.action,
    signal: options.submit.signal,
    fetchImpl: options.submit.fetchImpl,
    sleepImpl: options.submit.sleepImpl,
  });

  if (pollOutcome.kind === "not_found") {
    return pollOutcome;
  }

  return {
    kind: "terminal",
    opId: submitted.opId,
    response: pollOutcome.response,
  };
}
