import { createServer } from 'node:http';

// A controlled HTTP provider exercises the real Pi retry/compaction machinery.
// It is deliberately a provider stub, not evidence of a real model's task ability.
// Stream-interrupt scenarios serve the Anthropic Messages API and send an in-stream
// `event: error` after HTTP 200; they show Pi's retry state machine, not a real relay.
const ANTHROPIC = new Set(['stream-interrupt', 'stream-interrupt-control']);
const STREAM_ERROR_TEXT = {
  'stream-interrupt': 'Upstream response stream was interrupted',
  'stream-interrupt-control': 'Upstream response stream was rejected',
};

function anthropicEvent(response, type, fields) {
  response.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`);
}

function serveAnthropic(scenario, stats, response) {
  // Target: odd requests fail and even requests succeed. Control: every request fails.
  const fail = scenario === 'stream-interrupt-control' || stats.requests % 2 === 1;
  response.writeHead(200, { 'content-type': 'text/event-stream' });
  anthropicEvent(response, 'message_start', { message: { id: `probe-message-${stats.requests}`, type: 'message', role: 'assistant',
    model: 'controlled-anthropic', content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: 64, output_tokens: 0 } } });
  anthropicEvent(response, 'content_block_start', { index: 0, content_block: { type: 'text', text: '' } });
  if (fail) {
    stats.failures++;
    anthropicEvent(response, 'content_block_delta', { index: 0, delta: { type: 'text_delta', text: 'PARTIAL_BEFORE_INTERRUPT' } });
    // Field order matches the relay error recorded by the failed ruagent task.
    response.write(`event: error\ndata: ${JSON.stringify({ error: { message: STREAM_ERROR_TEXT[scenario], type: 'api_error' }, type: 'error' })}\n\n`);
    response.end();
    return;
  }
  anthropicEvent(response, 'content_block_delta', { index: 0, delta: { type: 'text_delta', text: 'CONTROLLED_PI_OK' } });
  anthropicEvent(response, 'content_block_stop', { index: 0 });
  anthropicEvent(response, 'message_delta', { delta: { stop_reason: 'end_turn', stop_sequence: null }, usage: { output_tokens: 8 } });
  anthropicEvent(response, 'message_stop', {});
  response.end();
}

export async function startControlledProvider(scenario) {
  const stats = { requests: 0, failures: 0 };
  if (ANTHROPIC.has(scenario)) stats.paths = [];
  const server = createServer(async (request, response) => {
    let body = '';
    for await (const chunk of request) body += chunk.toString('utf8');
    if (ANTHROPIC.has(scenario)) {
      const path = new URL(request.url, 'http://127.0.0.1').pathname;
      stats.paths.push(path);
      if (request.method !== 'POST' || path !== '/v1/messages') {
        response.writeHead(404, { 'content-type': 'application/json' });
        response.end(JSON.stringify({ type: 'error', error: { type: 'not_found_error', message: `CONTROLLED_UNEXPECTED_PATH ${request.method} ${path}` } }));
        return;
      }
      JSON.parse(body);
      stats.requests++;
      serveAnthropic(scenario, stats, response);
      return;
    }
    const payload = JSON.parse(body || '{}');
    if (scenario === 'resources') {
      stats.nativeSkill ||= body.includes('NATIVE_SKILL_CONTENT');
      stats.nativeTemplate ||= body.includes('NATIVE_TEMPLATE_VALUE');
      stats.customTool ||= payload.tools?.some(tool => tool.function?.name === 'probe_tool');
      stats.toolResult ||= body.includes('NATIVE_CUSTOM_TOOL_OK');
    }
    stats.requests++;
    const fail = scenario === 'retry-fail' || (scenario === 'retry' && stats.requests === 1) ||
      (scenario === 'compaction-fail' && stats.requests > 2);
    if (fail) {
      stats.failures++;
      response.writeHead(scenario === 'compaction-fail' ? 400 : 429, { 'content-type': 'application/json' });
      response.end(JSON.stringify({ error: { message: scenario === 'compaction-fail' ? 'CONTROLLED_COMPACTION_FAILURE' : 'Rate limit exceeded: CONTROLLED_RETRY', type: 'rate_limit_error' } }));
      return;
    }
    response.writeHead(200, { 'content-type': 'text/event-stream' });
    const chunk = value => response.write(`data: ${JSON.stringify({ id: 'probe-response', object: 'chat.completion.chunk', created: 1, model: 'controlled', ...value })}\n\n`);
    if (scenario === 'cancel-queue' && stats.requests === 1) {
      chunk({ choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'cancel-bash', type: 'function', function: { name: 'bash', arguments: JSON.stringify({ command: 'echo $$ > child.pid; sleep 30' }) } }] }, finish_reason: null }] });
      chunk({ choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] });
      response.end('data: [DONE]\n\n');
      return;
    }
    if (scenario === 'resources' && stats.requests === 3) {
      chunk({ choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'native-probe-tool', type: 'function', function: { name: 'probe_tool', arguments: '{}' } }] }, finish_reason: null }] });
      chunk({ choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }] });
      response.end('data: [DONE]\n\n');
      return;
    }
    chunk({ choices: [{ index: 0, delta: { role: 'assistant', content: scenario === 'oversize' ? '中文'.repeat(600000) : 'CONTROLLED_PI_OK' }, finish_reason: null }] });
    const overflow = scenario === 'compaction-fail' && stats.requests === 2;
    chunk({ choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: overflow ? 4090 : 64, completion_tokens: 8, total_tokens: overflow ? 4098 : 72 } });
    response.end('data: [DONE]\n\n');
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  if (ANTHROPIC.has(scenario)) return { server, stats, models: { providers: { controlled: {
    baseUrl: `http://127.0.0.1:${address.port}`, api: 'anthropic-messages', apiKey: 'local-probe',
    models: [{ id: 'controlled-anthropic', reasoning: false, contextWindow: 4096, maxTokens: 128 }],
  } } } };
  return { server, stats, models: { providers: { controlled: {
    baseUrl: `http://127.0.0.1:${address.port}/v1`, api: 'openai-completions', apiKey: 'local-probe',
    models: [{ id: 'controlled', reasoning: false, contextWindow: 4096, maxTokens: 128 }],
  } } } };
}
