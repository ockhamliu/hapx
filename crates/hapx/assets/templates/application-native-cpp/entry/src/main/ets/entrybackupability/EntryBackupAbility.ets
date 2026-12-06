import { hilog } from '@kit.PerformanceAnalysisKit';
import { BackupExtensionAbility, BundleVersion } from '@kit.CoreFileKit';

export default class EntryBackupAbility extends BackupExtensionAbility {
  async onBackup() { hilog.info(0x0000, 'hapx', 'onBackup'); await Promise.resolve(); }
  async onRestore(bundleVersion: BundleVersion) { hilog.info(0x0000, 'hapx', JSON.stringify(bundleVersion)); await Promise.resolve(); }
}
