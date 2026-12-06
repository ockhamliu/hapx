import { AbilityConstant, UIAbility, Want } from '@kit.AbilityKit';
import { hilog } from '@kit.PerformanceAnalysisKit';
import { window } from '@kit.ArkUI';
import { BusinessError } from '@kit.BasicServicesKit';

export default class EntryAbility extends UIAbility {
  onCreate(want: Want, launchParam: AbilityConstant.LaunchParam): void {
    hilog.info(0x0000, 'hapx', 'EntryAbility created');
  }

  onWindowStageCreate(windowStage: window.WindowStage): void {
    try {
      windowStage.loadContent('pages/Index', (error: BusinessError) => {
        if (error.code) {
          hilog.error(0x0000, 'hapx', 'Failed to load Index: %{public}s', error.message);
        }
      });
    } catch (error) {
      const businessError = error as BusinessError;
      hilog.error(0x0000, 'hapx', 'Failed to load Index: %{public}s', businessError.message);
    }
  }
}
