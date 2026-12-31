import assert from 'node:assert/strict'
import { test } from 'node:test'
import { relatedPhrase, shortTitle, splitThoughts } from './text.ts'

test('拆分明确的事项，保留具体说法', () => {
  assert.deepEqual(splitThoughts('  '), [])
  assert.deepEqual(splitThoughts('先看稿子，另外，给封面配图。顺便问问印刷进度'), [
    '先看稿子', '给封面配图', '问问印刷进度',
  ])
  assert.deepEqual(splitThoughts('第一段先放着；第二段再想想'), ['第一段先放着', '第二段再想想'])
  assert.deepEqual(splitThoughts('1. 第一段\n2. 第二段'), ['第一段', '第二段'])
  assert.deepEqual(splitThoughts('- 第一段\n- 第二段'), ['第一段', '第二段'])
})

test('不误切自然停顿、引文、段落或长文', () => {
  for (const text of [
    '方向对，继续。\n等确定后再做。',
    '先定这一版，另外两版保留。',
    '1.25\n2.48',
    '-5\n-7',
    '提到「继续；等一下」时先停',
    '去 https://example.org/x;y',
    '目录\n- 稿子\n- 插画',
    '不拆长文；'.repeat(200),
  ]) assert.deepEqual(splitThoughts(text), [text])
})

test('仅找回两段文本均包含的具体内容', () => {
  assert.equal(relatedPhrase('想想预算怎么调', '还记得那份预算吗'), '预算')
  assert.equal(relatedPhrase('我们再看看交互设计', '帮我整理交互设计方案'), '交互设计')
  assert.equal(relatedPhrase('我想继续上次的绘画', '我想继续上次的排练'), null)
  assert.equal(relatedPhrase('先做', '先做'), null)
  assert.equal(relatedPhrase('Nofy 的标志', '讨论 Nofy'), 'Nofy')
  assert.equal(relatedPhrase('cat', 'application'), null)
  assert.equal(relatedPhrase('提醒', ''), null)
})

test('标题取第一行，字素边界不切断组合表情', () => {
  assert.equal(shortTitle(' \n  一行\n二行'), '一行')
  assert.equal(shortTitle('绘图👩🏽‍🎨工作台', 4), '绘图👩🏽‍🎨…')
  assert.equal(shortTitle('中文', 2), '中文')
  assert.equal(shortTitle('中文', 0), '')
})
