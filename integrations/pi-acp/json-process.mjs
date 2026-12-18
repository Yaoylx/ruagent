import { spawn } from 'node:child_process';
import { EventEmitter } from 'node:events';
import { StringDecoder } from 'node:string_decoder';

export class JsonProcess extends EventEmitter {
  constructor(command, args, options = {}) {
    super();
    this.records = [];
    this.pending = new Map();
    this.sequence = 0;
    this.stderr = '';
    this.child = spawn(command, args, {
      ...options,
      detached: process.platform !== 'win32',
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    this.exited = new Promise(resolve => {
      this.child.once('exit', (code, signal) => {
        this.exit = { code, signal };
        const error = new Error(`process exited: ${JSON.stringify(this.exit)}`);
        for (const { reject } of this.pending.values()) reject(error);
        this.pending.clear();
        this.emit('exit', this.exit);
        resolve(this.exit);
      });
      this.child.once('error', error => {
        this.exit = { error: error.message };
        for (const { reject } of this.pending.values()) reject(error);
        this.pending.clear();
        this.emit('exit', this.exit);
        resolve(this.exit);
      });
    });
    this.child.stdin.on('error', () => {});
    this.child.stderr.on('data', chunk => {
      this.stderr = (this.stderr + chunk.toString('utf8')).slice(-65_536);
    });
    const decoder = new StringDecoder('utf8');
    let buffered = '';
    this.child.stdout.on('data', chunk => {
      buffered += decoder.write(chunk);
      for (let newline; (newline = buffered.indexOf('\n')) !== -1;) {
        const line = buffered.slice(0, newline).replace(/\r$/, '');
        buffered = buffered.slice(newline + 1);
        if (!line.trim()) continue;
        let record;
        try { record = JSON.parse(line); }
        catch { this.emit('prelude', line); continue; }
        this.records.push(record);
        const pending = record.id == null ? null : this.pending.get(String(record.id));
        if (pending && (record.type === 'response' || 'result' in record || 'error' in record)) {
          this.pending.delete(String(record.id));
          if (record.error || record.success === false) {
            pending.reject(new Error(JSON.stringify(record.error ?? record)));
          } else pending.resolve(record.result ?? record.data);
        }
        this.emit('record', record);
      }
    });
  }

  write(record) {
    if (this.exit) throw new Error('process already exited');
    this.child.stdin.write(JSON.stringify(record) + '\n');
  }

  async request(fields, timeout = 20_000) {
    const id = `probe-${++this.sequence}`;
    let timer;
    try {
      return await new Promise((resolve, reject) => {
        timer = setTimeout(() => {
          this.pending.delete(id);
          reject(new Error(`request timed out: ${fields.method ?? fields.type}`));
        }, timeout);
        this.pending.set(id, { resolve, reject });
        try { this.write({ ...fields, id }); }
        catch (error) { this.pending.delete(id); reject(error); }
      });
    } finally { clearTimeout(timer); }
  }

  async waitFor(predicate, { after = 0, timeout = 20_000 } = {}) {
    const existing = this.records.slice(after).find(predicate);
    if (existing) return existing;
    if (this.exit) throw new Error('process already exited');
    return new Promise((resolve, reject) => {
      const cleanup = () => {
        clearTimeout(timer);
        this.off('record', onRecord);
        this.off('exit', onExit);
      };
      const onRecord = record => {
        if (!predicate(record)) return;
        cleanup(); resolve(record);
      };
      const onExit = () => { cleanup(); reject(new Error('process exited before expected event')); };
      const timer = setTimeout(() => { cleanup(); reject(new Error('event timed out')); }, timeout);
      this.on('record', onRecord);
      this.on('exit', onExit);
    });
  }

  signal(signal) {
    try {
      if (process.platform === 'win32') this.child.kill(signal);
      else process.kill(-this.child.pid, signal);
    } catch (error) { if (error.code !== 'ESRCH') throw error; }
  }

  async close(grace = 2_000) {
    if (!this.exit) this.child.stdin.end();
    if (!await within(this.exited, grace)) {
      this.signal('SIGTERM');
      if (!await within(this.exited, 1_000)) {
        this.signal('SIGKILL');
        await this.exited;
      }
    }
    return this.exit;
  }
}

async function within(promise, milliseconds) {
  let timer;
  try {
    return await Promise.race([
      promise.then(() => true),
      new Promise(resolve => { timer = setTimeout(() => resolve(false), milliseconds); }),
    ]);
  } finally { clearTimeout(timer); }
}
