import test from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import * as native from '../src/lib/markdown.ts';
const browser = createRequire(import.meta.url)('../../swarmhub/static/hub/markdown.js');
const sample = '# Result\n\nA **bold** and *careful* answer with `x < 2`.\n\n1. First\n2. Second\n   - Nested\n\n> Recorded evidence\n\n```sh\nprintf "<script>literal</script>"\nnpm test\n```\n\n| Check | Result |\n| --- | --- |\n| Build | **Passed** |';
for (const [name, parser] of [['native',native],['browser',browser]]) {
  test(name+': paragraphs, emphasis, nested lists, code and tables remain structured text',()=>{
    const blocks=parser.parseMarkdown(sample);
    assert.deepEqual(blocks.map(b=>b.type),['heading','paragraph','list','quote','code','table']);
    assert.equal(blocks[2].items[1][1].type,'list');
    assert.equal(blocks[4].text,'printf "<script>literal</script>"\nnpm test');
    assert.equal(blocks[5].rows[0][1][0].type,'strong');
  });
  test(name+': executable URLs, credential URLs, HTML and remote images stay inert',()=>{
    for (const value of ['javascript:alert(1)','JaVaScRiPt:alert(1)','data:text/html,<script>x</script>','file:///private/key','//evil.test','https://user:password@evil.test','https:\\evil.test','java\nscript:alert(1)','mailto:a@b.test?body=secret']) assert.equal(parser.safeHref(value),null,value);
    assert.equal(parser.safeHref('https://example.test/docs#install'),'https://example.test/docs#install');
    const parts=parser.inlineMarkdown('<img src=x onerror=alert(1)> ![remote](https://evil.test/beacon) [bad](javascript:alert(1)) [safe](https://example.test/docs)');
    assert.equal(parts.filter(p=>p.type==='link').length,1);
    assert.equal(parts.find(p=>p.type==='link').href,'https://example.test/docs');
    assert(parts.some(p=>p.type==='text'&&p.text.includes('<img src=x onerror=alert(1)>')));
    assert(parts.some(p=>p.type==='text'&&p.text==='[Image: remote]'));
    assert.equal(JSON.stringify(parts).includes('"type":"image"'),false);
  });
  test(name+': legacy planner JSON exposes its actual summary and retains raw details',()=>{
    const input=JSON.stringify({summary:'## Plan\n\n- Check dependencies',jobs:[{stage:'test',command:'do not execute'}]});
    const shown=parser.summaryText(input);
    assert.equal(shown.text,'## Plan\n\n- Check dependencies');
    assert.equal(JSON.parse(shown.raw).jobs[0].command,'do not execute');
    assert.equal(parser.summaryText('{"status":"done"}').text,'{"status":"done"}');
    assert.equal(parser.summaryText('Before {"summary":"different"}').raw,null);
  });
}
test('browser parser stays equivalent to its canonical native source',()=>assert.deepEqual(browser.parseMarkdown(sample),native.parseMarkdown(sample)));

import { linkDestination as destination } from "../src/lib/markdown.ts";

test("a link's real destination is named beside any label", () => {
  assert.equal(destination("https://evil.example/approve?x=1"), "evil.example");
  assert.equal(destination("mailto:owner@example.com"), "owner@example.com");
});
