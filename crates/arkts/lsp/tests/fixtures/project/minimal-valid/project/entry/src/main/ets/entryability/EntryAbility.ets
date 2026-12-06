import { AbilityStage } from '@kit.AbilityKit';

export default class EntryAbilityStage extends AbilityStage {
  onCreate(): void {
    console.info('entry stage created');
  }
}