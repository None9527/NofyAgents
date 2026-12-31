import assert from 'node:assert/strict'
import { test } from 'node:test'
import { topicCue, findReturn } from './return.ts'
import { capture, emptySpace } from './workspace.ts'

test('只有提到约定的主题才带回原话', () => {
  const text = '下次聊到「交互」的时候，提醒我核对返回位置'
  assert.deepEqual(topicCue(text), { topic: '交互', content: '核对返回位置' })
  assert.equal(topicCue('明天提醒我核对返回位置'), null)
  const { added } = capture(emptySpace, { text, aside: true })
  assert.equal(findReturn('返回位置放在哪里', added, new Set()), undefined)
  assert.equal(findReturn('继续讨论交互', added, new Set())?.reminder, '核对返回位置')
})

test('明确约定比碰巧重合的词优先，完成或忽略后不重复', () => {
  const { added } = capture(emptySpace, { text: '等我提到光标，提醒我检查选区', aside: true })
  const other = capture(emptySpace, { text: '选区和光标的颜色', aside: true }).added
  const context = '修正选区和光标'
  assert.equal(findReturn(context, [...other, ...added], new Set())?.id, added[0].id)
  assert.equal(findReturn(context, added, new Set([added[0].id])), undefined)
  assert.equal(findReturn(context, [{ ...added[0], done: true }], new Set()), undefined)
})
