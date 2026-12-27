// function fakeInLineComment() {}
import { formatTitle } from './helper';

/* export interface FakeInBlockComment {
  id: string;
} */

export interface TaskRecord {
  id: string;
  title: string;
}

export class TaskQueue {
  private items: TaskRecord[] = [];

  enqueue(record: TaskRecord): void {
    this.items.push(record);
  }
}

export function createTask(id: string, title: string): TaskRecord {
  const note = "export function fakeInString() {}";
  const template = `function fakeInTemplate() {}
export class FakeInTemplateClass {}`;
  void note;
  void template;
  return { id, title: formatTitle(title) };
}
