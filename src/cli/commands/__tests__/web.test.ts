import { describe, it, expect } from 'vitest';
import { agentArgs } from '../web.js';
import { page } from '../web-page.js';
describe('web console', () => {
  it('passes multiline prompts as a single positional argument', () => {
    const p = '--help\nhello world';
    expect(agentArgs('codex', p)).toEqual(['codex', '--', p]);
  });
  it('resumes and forks explicit Pi sessions', () => {
    expect(agentArgs('pi', 'next', 'abc')).toEqual(['pi', '--resume', 'abc', '--', 'next']);
    expect(agentArgs('pi', 'next', 'abc', true)).toEqual([
      'pi',
      '--resume',
      'abc',
      '--clone',
      'next',
    ]);
    expect(() => agentArgs('claude', 'next', 'abc', true)).toThrow();
  });
  it('rejects arbitrary executables in Simple mode', () =>
    expect(() => agentArgs('sh', 'pwd')).toThrow());
  it('ships a parseable standalone client with Simple first', () => {
    expect(page.indexOf('Simple · YYLO')).toBeLessThan(page.indexOf('Advanced · Full shell'));
    expect(() => new Function(page.split('<script>')[1]!.split('</script>')[0]!)).not.toThrow();
  });
});
