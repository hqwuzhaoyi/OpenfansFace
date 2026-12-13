import { test } from "node:test";
import assert from "node:assert/strict";
import {
  OperationClientError,
  isPollTerminal,
  parseArchiveProgressResponse,
  parsePersonBatchProgressResponse,
  pollOperation,
  submitAndPollOperation,
  submitOperation,
} from "../lib/operations-client.ts";

function jsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

test("isPollTerminal classifies terminal vs in-flight states accurately", () => {
  for (const terminal of [
    "complete",
    "rejected",
    "failed",
    "rolled_back",
    "cancelled",
    "recovery_needed",
  ]) {
    assert.equal(isPollTerminal(terminal), true, `${terminal} should be terminal`);
  }
  for (const nonTerminal of [
    "queued",
    "running",
    "rolling_back",
    "",
    null,
    undefined,
  ]) {
    assert.equal(
      isPollTerminal(nonTerminal),
      false,
      `${String(nonTerminal)} should not be terminal`,
    );
  }
});

test("HTTP 202 -> queued -> running -> complete happy path stops immediately on complete", async () => {
  const requests = [];
  const sleeps = [];
  const progressEvents = [];
  let acceptedEvent = null;

  const pollQueue = [
    jsonResponse({ id: "op-happy", action: "review-delete", status: "queued", phase: "queued" }),
    jsonResponse({ id: "op-happy", action: "review-delete", status: "running", phase: "ledger_commit_intent", completed: 1, total: 2 }),
    jsonResponse({
      id: "op-happy",
      action: "review-delete",
      status: "complete",
      phase: "finalized",
      completed: 2,
      total: 2,
      result: { ok: true, id: "op-happy", person: "", changed: 2, staged: true },
    }),
  ];

  const outcome = await submitAndPollOperation({
    action: "review-delete",
    submit: {
      url: "/api/persons/manage",
      opId: "op-happy",
      body: { mode: "execute", async: true, request: { action: "review-delete" } },
      fetchImpl: async (url, init) => {
        requests.push({ url: String(url), method: init?.method, body: init?.body ? JSON.parse(String(init.body)) : null });
        if (init?.method === "POST") {
          return jsonResponse({ id: "op-happy", status: "queued", accepted: true }, 202);
        }
        assert.ok(pollQueue.length > 0, "poll should not continue after terminal response");
        return pollQueue.shift();
      },
      sleepImpl: async (ms) => {
        sleeps.push(ms);
      },
    },
    pollUrl: (opId) => `/api/persons/manage?id=${encodeURIComponent(opId)}`,
    onAccepted: (accepted) => {
      acceptedEvent = accepted;
    },
    poll: {
      initialDelayMs: 50,
      intervalMs: 250,
      onProgress: (res) => {
        progressEvents.push({ status: res.status, phase: res.phase });
      },
    },
  });

  assert.deepEqual(acceptedEvent, {
    kind: "accepted",
    opId: "op-happy",
    status: "queued",
    raw: { id: "op-happy", status: "queued", accepted: true },
  });
  assert.equal(requests.length, 4);
  assert.equal(requests[0].method, "POST");
  assert.equal(requests[0].body.op_id, "op-happy");
  assert.deepEqual(
    requests.slice(1).map((r) => r.url),
    [
      "/api/persons/manage?id=op-happy",
      "/api/persons/manage?id=op-happy",
      "/api/persons/manage?id=op-happy",
    ],
  );
  assert.deepEqual(progressEvents, [
    { status: "queued", phase: "queued" },
    { status: "running", phase: "ledger_commit_intent" },
  ]);
  assert.deepEqual(sleeps, [50, 250, 250]);
  assert.equal(outcome.kind, "terminal");
  assert.equal(outcome.response.status, "complete");
  assert.deepEqual(outcome.response.result, {
    ok: true,
    id: "op-happy",
    person: "",
    changed: 2,
    staged: true,
  });
});

test("HTTP 202 -> rejected with structured OperationError stops immediately and surfaces exact message", async () => {
  const sleeps = [];
  let pollCount = 0;

  const outcome = await submitAndPollOperation({
    action: "review-peach-handoff",
    submit: {
      url: "/api/persons/manage",
      opId: "op-rej-1",
      body: { mode: "execute", async: true, request: { action: "review-peach-handoff" } },
      fetchImpl: async (_url, init) => {
        if (init?.method === "POST") {
          return jsonResponse({ id: "op-rej-1", status: "queued", accepted: true }, 202);
        }
        pollCount++;
        return jsonResponse({
          id: "op-rej-1",
          action: "review-peach-handoff",
          status: "rejected",
          phase: "rejected",
          error: "源文件已被其他操作移走或删除",
          operation_error: {
            http_status: 409,
            code: "source_changed",
            message: "源文件已被其他操作移走或删除",
            path: "/mnt/media2/inbox/a.mp4",
            vid: "vid-1",
            conflicting_op_id: "op-win-1",
            retryable: false,
          },
        });
      },
      sleepImpl: async (ms) => {
        sleeps.push(ms);
      },
    },
    pollUrl: (opId) => `/api/persons/manage?id=${encodeURIComponent(opId)}`,
    poll: {
      intervalMs: 1000,
    },
  });

  assert.equal(pollCount, 1);
  assert.deepEqual(sleeps, []);
  assert.equal(outcome.kind, "terminal");
  assert.equal(outcome.response.status, "rejected");
  assert.deepEqual(outcome.response.error, {
    http_status: 409,
    code: "source_changed",
    message: "源文件已被其他操作移走或删除",
    path: "/mnt/media2/inbox/a.mp4",
    vid: "vid-1",
    conflicting_op_id: "op-win-1",
    retryable: false,
  });
});

test("HTTP 202 -> rejected via /api/plan/progress stops immediately and surfaces exact OperationError", async () => {
  const sleeps = [];
  let pollCount = 0;

  const outcome = await submitAndPollOperation({
    action: "archive",
    submit: {
      url: "/api/plan/apply",
      opId: "op-arch-rej",
      opIdField: "operation_id",
      body: { vids: ["v1"], version: "v1", async: true },
      fetchImpl: async (_url, init) => {
        if (init?.method === "POST") {
          return jsonResponse({ id: "op-arch-rej", status: "queued", accepted: true }, 202);
        }
        pollCount++;
        return jsonResponse({
          job: {
            id: "op-arch-rej",
            kind: "archive",
            title: "归档视频",
            status: "rejected",
            stage: "预检未通过",
            error: "行版本已过期，请刷新待归档列表",
            operation_error: {
              http_status: 409,
              code: "stale_row_version",
              message: "行版本已过期，请刷新待归档列表",
              vid: "v1",
              retryable: false,
            },
          },
          error: {
            http_status: 409,
            code: "stale_row_version",
            message: "行版本已过期，请刷新待归档列表",
            vid: "v1",
            retryable: false,
          },
          result: {
            ok: false,
            rejected: true,
            id: "op-arch-rej",
            errors: ["行版本已过期，请刷新待归档列表"],
          },
        });
      },
      sleepImpl: async (ms) => {
        sleeps.push(ms);
      },
    },
    pollUrl: (opId) => `/api/plan/progress?id=${encodeURIComponent(opId)}`,
    poll: {
      intervalMs: 1000,
      parseResponse: parseArchiveProgressResponse,
    },
  });

  assert.equal(pollCount, 1);
  assert.deepEqual(sleeps, []);
  assert.equal(outcome.kind, "terminal");
  assert.equal(outcome.response.status, "rejected");
  assert.equal(outcome.response.error?.code, "stale_row_version");
  assert.equal(outcome.response.error?.message, "行版本已过期，请刷新待归档列表");
  assert.equal(outcome.response.error?.vid, "v1");
  assert.equal(outcome.response.error?.retryable, false);
});

test("null job and HTTP 404 stop /integration polling immediately without looping", async () => {
  const nullSleeps = [];
  let nullPolls = 0;
  const nullOutcome = await pollOperation({
    url: "/api/plan/progress?id=missing-1",
    opId: "missing-1",
    parseResponse: parseArchiveProgressResponse,
    fetchImpl: async () => {
      nullPolls++;
      return jsonResponse({ job: null });
    },
    sleepImpl: async (ms) => {
      nullSleeps.push(ms);
    },
  });

  assert.equal(nullPolls, 1);
  assert.deepEqual(nullSleeps, []);
  assert.equal(nullOutcome.kind, "not_found");
  assert.equal(nullOutcome.opId, "missing-1");
  assert.equal(nullOutcome.error.http_status, 404);

  const notFoundSleeps = [];
  let notFoundPolls = 0;
  const notFoundOutcome = await pollOperation({
    url: "/api/plan/progress?id=missing-404",
    opId: "missing-404",
    parseResponse: parseArchiveProgressResponse,
    fetchImpl: async () => {
      notFoundPolls++;
      return jsonResponse({ error: "找不到操作记录", code: "not_found" }, 404);
    },
    sleepImpl: async (ms) => {
      notFoundSleeps.push(ms);
    },
  });

  assert.equal(notFoundPolls, 1);
  assert.deepEqual(notFoundSleeps, []);
  assert.equal(notFoundOutcome.kind, "not_found");
  assert.equal(notFoundOutcome.error.code, "not_found");
  assert.equal(notFoundOutcome.error.message, "找不到操作记录");

  for (const [jobStatus, expectedStatus] of [
    ["error", "failed"],
    ["failed", "failed"],
    ["recovery_needed", "recovery_needed"],
    ["rolled_back", "rolled_back"],
    ["cancelled", "cancelled"],
  ]) {
    let polls = 0;
    const sleeps = [];
    const terminalOutcome = await pollOperation({
      url: "/api/plan/progress?id=op-term",
      opId: "op-term",
      parseResponse: parseArchiveProgressResponse,
      fetchImpl: async () => {
        polls++;
        return jsonResponse({
          job: {
            id: "op-term",
            kind: "archive",
            status: jobStatus,
            error: `terminal:${jobStatus}`,
          },
        });
      },
      sleepImpl: async (ms) => {
        sleeps.push(ms);
      },
    });
    assert.equal(polls, 1);
    assert.deepEqual(sleeps, []);
    assert.equal(terminalOutcome.kind, "terminal");
    assert.equal(terminalOutcome.response.status, expectedStatus);
    assert.equal(terminalOutcome.response.error?.message, `terminal:${jobStatus}`);
  }
});

test("transient network failures use bounded backoff and exit cleanly when retry budget is exhausted", async () => {
  const sleeps = [];
  const transientNotifications = [];
  let polls = 0;

  await assert.rejects(
    () =>
      pollOperation({
        url: "/api/persons/manage?id=op-net-fail",
        opId: "op-net-fail",
        maxTransientErrors: 4,
        baseBackoffMs: 100,
        maxBackoffMs: 250,
        onTransientError: (err, attempt, delayMs) => {
          transientNotifications.push({
            attempt,
            delayMs,
            retryable: err.retryable,
            resultUnknown: err.resultUnknown,
          });
        },
        fetchImpl: async () => {
          polls++;
          throw new TypeError("Failed to fetch");
        },
        sleepImpl: async (ms) => {
          sleeps.push(ms);
        },
      }),
    (err) => {
      assert.ok(err instanceof OperationClientError);
      assert.equal(err.code, "network_error");
      assert.equal(err.retryable, true);
      assert.equal(err.resultUnknown, true);
      return true;
    },
  );

  assert.equal(polls, 4);
  assert.deepEqual(sleeps, [100, 200, 250]);
  assert.deepEqual(transientNotifications, [
    { attempt: 1, delayMs: 100, retryable: true, resultUnknown: true },
    { attempt: 2, delayMs: 200, retryable: true, resultUnknown: true },
    { attempt: 3, delayMs: 250, retryable: true, resultUnknown: true },
  ]);

  // Recovering after 2 transient failures resets the error budget before completion.
  const recoverySleeps = [];
  const responses = [
    () => {
      throw new TypeError("ECONNRESET");
    },
    () => jsonResponse({ error: "gateway busy" }, 503),
    () => jsonResponse({ id: "op-recover", status: "running", phase: "moving" }),
    () => {
      throw new TypeError("ECONNRESET");
    },
    () =>
      jsonResponse({
        id: "op-recover",
        status: "complete",
        result: { ok: true, id: "op-recover" },
      }),
  ];
  const recovered = await pollOperation({
    url: "/api/persons/manage?id=op-recover",
    opId: "op-recover",
    intervalMs: 75,
    maxTransientErrors: 3,
    baseBackoffMs: 100,
    maxBackoffMs: 400,
    fetchImpl: async () => responses.shift()(),
    sleepImpl: async (ms) => {
      recoverySleeps.push(ms);
    },
  });

  assert.equal(recovered.kind, "terminal");
  assert.equal(recovered.response.status, "complete");
  // Backoff after attempt 1 (100), attempt 2 (200), running interval (75), reset attempt 1 (100)
  assert.deepEqual(recoverySleeps, [100, 200, 75, 100]);
});

test("idempotent client op_id is preserved across submit retries and 4xx never retries", async () => {
  const sentBodies = [];
  const sleeps = [];

  const acceptedOutcome = await submitOperation({
    url: "/api/persons/manage",
    maxRetries: 2,
    baseBackoffMs: 150,
    maxBackoffMs: 500,
    body: { mode: "execute", async: true, request: { action: "review-delete" } },
    fetchImpl: async (_url, init) => {
      sentBodies.push(JSON.parse(String(init?.body)));
      if (sentBodies.length < 3) {
        throw new TypeError("network drop");
      }
      return jsonResponse(
        { id: sentBodies[0].op_id, status: "queued", accepted: true },
        202,
      );
    },
    sleepImpl: async (ms) => {
      sleeps.push(ms);
    },
  });

  assert.equal(sentBodies.length, 3);
  const generatedId = sentBodies[0].op_id;
  assert.match(generatedId, /^[0-9a-f-]{36}$/i);
  assert.equal(sentBodies[1].op_id, generatedId);
  assert.equal(sentBodies[2].op_id, generatedId);
  assert.equal(acceptedOutcome.kind, "accepted");
  assert.equal(acceptedOutcome.opId, generatedId);
  assert.deepEqual(sleeps, [150, 300]);

  // Explicit opId with body builder preserves exact operation_id across 503 retry
  const builderBodies = [];
  const builderOutcome = await submitOperation({
    url: "/api/plan/apply",
    opId: "explicit-op-123",
    maxRetries: 2,
    baseBackoffMs: 100,
    body: (opId) => ({ operation_id: opId, vids: ["v1"], version: "v1" }),
    fetchImpl: async (_url, init) => {
      builderBodies.push(JSON.parse(String(init?.body)));
      if (builderBodies.length === 1) {
        return jsonResponse({ error: "服务暂时不可用", code: "unavailable" }, 503);
      }
      return jsonResponse({ ok: true, moved: 1, remaining: 0, errors: [] }, 200);
    },
    sleepImpl: async () => {},
  });

  assert.equal(builderBodies.length, 2);
  assert.equal(builderBodies[0].operation_id, "explicit-op-123");
  assert.equal(builderBodies[1].operation_id, "explicit-op-123");
  assert.equal(builderOutcome.kind, "complete");

  // Non-retryable HTTP 409 fails on first attempt without retrying
  let conflictCalls = 0;
  await assert.rejects(
    () =>
      submitOperation({
        url: "/api/persons/manage",
        opId: "op-409",
        maxRetries: 3,
        body: { mode: "execute" },
        fetchImpl: async () => {
          conflictCalls++;
          return jsonResponse(
            {
              error: "目标文件已存在",
              code: "target_exists",
              path: "/mnt/media2/creators/A/video.mp4",
            },
            409,
          );
        },
        sleepImpl: async () => {
          assert.fail("409 conflict must never sleep or retry");
        },
      }),
    (err) => {
      assert.ok(err instanceof OperationClientError);
      assert.equal(err.http_status, 409);
      assert.equal(err.code, "target_exists");
      assert.equal(err.message, "目标文件已存在");
      assert.equal(err.retryable, false);
      assert.equal(err.resultUnknown, false);
      return true;
    },
  );
  assert.equal(conflictCalls, 1);
});

test("parsePersonBatchProgressResponse normalizes queued, running, rejected, and complete receipts", () => {
  const queued = parsePersonBatchProgressResponse(
    { id: "b1", status: "preview", completed: [], remaining: ["A", "B"] },
    { opId: "b1" },
  );
  assert.equal(queued?.status, "queued");
  assert.equal(queued?.completed, 0);
  assert.equal(queued?.total, 2);

  const rejected = parsePersonBatchProgressResponse(
    {
      id: "b1",
      status: "rejected",
      completed: [],
      remaining: ["A"],
      error: "人物队列引用已变更",
      operation_error: {
        http_status: 409,
        code: "person_references_changed",
        message: "人物队列引用已变更",
        retryable: false,
      },
    },
    { opId: "b1" },
  );
  assert.equal(isPollTerminal(rejected?.status), true);
  assert.equal(rejected?.error?.code, "person_references_changed");
  assert.equal(rejected?.error?.message, "人物队列引用已变更");
});

test("AbortSignal cancels polling cleanly without extra fetches", async () => {
  const controller = new AbortController();
  let polls = 0;

  await assert.rejects(
    () =>
      pollOperation({
        url: "/api/plan/progress?id=op-abort",
        opId: "op-abort",
        signal: controller.signal,
        intervalMs: 1000,
        fetchImpl: async () => {
          polls++;
          return jsonResponse({ id: "op-abort", status: "running" });
        },
        sleepImpl: async (_ms, signal) => {
          controller.abort();
          if (signal?.aborted) {
            const err = new Error("Aborted");
            err.name = "AbortError";
            throw err;
          }
        },
      }),
    (err) => err instanceof Error && err.name === "AbortError",
  );
  assert.equal(polls, 1);
});
