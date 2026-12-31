import { test } from 'node:test'
import assert from 'node:assert/strict'
import { capture, changeItem, emptySpace, removeThoughts, revise, visit } from './workspace.ts'

test('一次输入拆开三条，保留完整原话和共同出处', () => {
  const text = '先把交互想清楚。另外，整理已经确认的原则；晚些再看视觉'
  const { next, added, combined } = capture(emptySpace, { text })
  assert.equal(next.items.length, 3)
  const main = next.items.find(item => item.id === next.active)!
  assert.equal(main.text, '先把交互想清楚')
  assert.equal(main.revisions[0].text, text)
  assert.equal(combined, text)
  assert.ok(added.every(item => item.source?.parent === main.id && item.source.quote === text))
  assert.equal(emptySpace.items.length, 0)
})

test('随手记保留选中的原话，来回切换不影响原稿和草稿', () => {
  const { next } = capture(emptySpace, { text: '保持正在阅读的原文' })
  next.drafts = { [next.active]: '未完成的半句' }
  const { next: branched, added } = capture(next, { text: '阅读时不要跳走', aside: true, quote: '正在阅读' })
  assert.equal(branched.active, next.active)
  assert.equal(added[0].source?.quote, '正在阅读')
  const side = visit(branched, added[0].id)
  const back = visit(side, side.trail.at(-1)!)
  assert.deepEqual(back, branched)
  assert.deepEqual(back.items.find(item => item.id === next.active), next.items[0])
})

test('重新编辑已完成的内容，当前稿和历史记录独立', () => {
  const { next } = capture(emptySpace, { text: '原话' })
  const done = changeItem(next, next.active, { done: true })
  const edited = revise(done.items[0], '新表述', '手动修改前')
  assert.equal(edited.done, false)
  assert.equal(edited.revisions[0].text, '原话')
  assert.equal(done.items[0].text, '原话')
  assert.equal(done.items[0].done, true)
})

test('移除正在看的分支后回到上一个位置，清理分支的草稿', () => {
  const { next, added } = capture(emptySpace, { text: '原话；分支' })
  const side = visit(next, added[0].id)
  side.drafts = { [side.active]: '片段', ['aside:' + side.active]: '另一个片段' }
  const back = removeThoughts(side, [side.active])
  assert.equal(back.active, next.active)
  assert.deepEqual(back.trail, [])
  assert.deepEqual(back.drafts, {})
})

test('关闭自动拆分后保留原句；空白输入不创建记录', () => {
  const text = '先思考；再行动'
  const {next} = capture({ ...emptySpace, automatic: false }, {text})
  assert.equal(next.items[0].text, text)
  assert.deepEqual(capture(next, {text: '  '}).next, next)
})
