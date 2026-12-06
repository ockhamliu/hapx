/**
 * Synthetic ArkTS component for semantic comparison fixtures.
 *
 * This page intentionally combines named imports, decorators, component
 * state, asynchronous continuations, builders, and ArkUI attribute chains.
 * It does not contain code from an external project.
 */

import { common } from '@kit.AbilityKit';
import { BusinessError } from '@kit.BasicServicesKit';

const DEFAULT_SCALE = 1.0;
const DEFAULT_COUNT = 3;
const DEFAULT_LABEL = 'sample';

// The named imports below are anchors for completion fixtures.
import DemoItem from '../viewmodel/DemoItem';
import { DemoConstants as ZoneConst } from '../common/constants/DemoConstants';
import DemoViewModel from '../viewmodel/DemoViewModel';

interface DemoTheme {
  foreground: string;
  background: string;
}

// The decorator completion anchors on the at-sign below.
@Preview
@Component
export struct DemoComponent {
  @State currentIndex: number = 0;
  @State currentLabel: string = DEFAULT_LABEL;
  @State currentScale: number = DEFAULT_SCALE;
  private abilityContext?: common.UIAbilityContext;
  private scroller: Scroller = new Scroller();
  private viewModel: DemoViewModel = new DemoViewModel();
  private items: DemoItem[] = [];
  private theme: DemoTheme = {
    foreground: ZoneConst.foreground,
    background: ZoneConst.background,
  };

  aboutToAppear(): void {
    this.abilityContext = this.getUIContext().getHostContext() as common.UIAbilityContext;
    this.loadItems();
  }

  onPageShow(): void {
    this.refreshSelection();
  }

  onPageHide(): void {
    this.scroller.scrollToIndex(0);
  }

  private refreshSelection(): void {
    if (this.items.length === 0) {
      this.currentIndex = 0;
      return;
    }
    this.currentIndex = Math.min(this.currentIndex, this.items.length - 1);
  }

  private loadItems(): void {
    this.viewModel
      .load()
      .then((items: DemoItem[]) => {
        this.items = items;
        this.refreshSelection();
      })
      .catch((error: BusinessError) => {
        console.error(`load failed: ${error.code}`);
      });
  }

  private selectItem(index: number): void {
    if (index < 0 || index >= this.items.length) {
      return;
    }
    this.currentIndex = index;
    this.currentLabel = this.items[index].label;
  }

  private increaseScale(): void {
    this.currentScale = Math.min(this.currentScale + 0.1, 2.0);
  }

  private decreaseScale(): void {
    this.currentScale = Math.max(this.currentScale - 0.1, 0.5);
  }

  @Builder
  headerBuilder(): void {
    Row({ space: 12 }) {
      Text(this.currentLabel)
        .fontSize(20)
        .fontWeight(FontWeight.Medium)
        .maxLines(1)
        .textOverflow({ overflow: TextOverflow.Ellipsis });
      Blank();
      Button('+')
        .onClick(() => this.increaseScale())
        .width(32)
        .height(32);
      Button('-')
        .onClick(() => this.decreaseScale())
        .width(32)
        .height(32);
    }
    .width('100%')
    .padding({ left: 16, right: 16, top: 12, bottom: 12 });
  }

  @Builder
  itemBuilder(item: DemoItem, index: number): void {
    Row({ space: 12 }) {
      Text(`${index + 1}`)
        .fontSize(14)
        .fontColor(this.theme.foreground)
        .width(28);
      Column({ space: 4 }) {
        Text(item.label)
          .fontSize(16)
          .fontWeight(FontWeight.Medium);
        Text(item.description)
          .fontSize(12)
          .fontColor(Color.Gray);
      }
      .alignItems(HorizontalAlign.Start)
      .layoutWeight(1);
      Text(`${DEFAULT_COUNT}`)
        .fontSize(12)
        .fontColor(Color.Gray);
    }
    .width('100%')
    .constraintSize({ minHeight: 56 })
    .padding({ left: 16, right: 16, top: 8, bottom: 8 })
    .backgroundColor(index === this.currentIndex ? Color.LightGray : Color.White)
    .onClick(() => this.selectItem(index));
  }

  @Builder
  listBuilder(): void {
    List({ scroller: this.scroller }) {
      ForEach(this.items, (item: DemoItem, index: number) => {
        ListItem() {
          this.itemBuilder(item, index);
        };
      }, (item: DemoItem) => item.id);
    }
    .height('100%')
    .width('100%')
    .scrollBar(BarState.Auto)
    .edgeEffect(EdgeEffect.Spring)
    .cachedCount(8);
  }

  @Builder
  controlBuilder(): void {
    Column({ space: 10 }) {
      Row({ space: 10 }) {
        Text('Primary')
          .fontSize(14)
          .fontColor(this.theme.foreground);
        Toggle({ type: ToggleType.Switch, isOn: this.currentScale > 1.0 })
          .onChange((isOn: boolean) => {
            this.currentScale = isOn ? 1.25 : 1.0;
          });
      }
      Row({ space: 10 }) {
        Text('Secondary')
          .fontSize(14)
          .fontColor(this.theme.foreground);
        Slider({ value: this.currentScale, min: 0.5, max: 2.0, step: 0.1 })
          .onChange((value: number) => {
            this.currentScale = value;
          });
      }
    }
    .alignItems(HorizontalAlign.Start)
    .width('100%')
    .padding({ left: 16, right: 16, top: 8, bottom: 8 });
  }

  @Builder
  footerBuilder(): void {
    Row({ space: 12 }) {
      Text(`Scale ${this.currentScale.toFixed(1)}`)
        .fontSize(12)
        .fontColor(Color.Gray);
      Blank();
      Button('Reset')
        .onClick(() => {
          this.currentIndex = 0;
          this.currentScale = DEFAULT_SCALE;
        })
        .height(32)
        .fontSize(12);
    }
    .width('100%')
    .padding({ left: 16, right: 16, top: 8, bottom: 12 })
    .alignItems(VerticalAlign.Center);
  }

  private alignPreview(): void {
    Stack({ alignContent: Alignment.Center }) {
      this.listBuilder();
    }
    .alignContent(Alignment.Center)
    .width('100%')
    .height('100%');
  }

  private alignFooter(): void {
    Column() {
      this.footerBuilder();
    }
    .alignContent(Alignment.Center)
    .width('100%');
  }

  build(): void {
    Column() {
      this.headerBuilder();
      this.alignPreview();
      this.controlBuilder();
      this.alignFooter();
    }
    .width('100%')
    .height('100%')
    .backgroundColor(this.theme.background);
  }
}
