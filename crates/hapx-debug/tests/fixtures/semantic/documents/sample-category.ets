/**
 * Synthetic ArkTS catalog page for semantic comparison fixtures.
 *
 * The page is larger than the component fixture and combines routing,
 * filtering, grouped rendering, selection state, and asynchronous loading.
 * It is written for this repository and does not contain external source.
 */

import { BusinessError } from '@kit.BasicServicesKit';
import { AnimatedMap, NavRouterMap, NavStackMap, RouterModule } from '../../router';
import { CatalogEntry, CatalogGroup, CatalogModel } from '../model/CatalogModel';
import { CatalogStore } from '../store/CatalogStore';
import { Logger } from '../../common/Logger';

const PAGE_TITLE = 'Catalog';
const DEFAULT_LIMIT = 20;
const DEFAULT_OFFSET = 0;
const EMPTY_LABEL = 'No entries';
const PRIMARY_STACK = NavStackMap.MAIN_STACK;
const PREVIEW_STACK = NavStackMap.PREVIEW_STACK;

interface CatalogFilter {
  title: string;
  enabled: boolean;
  minimum: number;
}

interface CatalogSummary {
  total: number;
  visible: number;
  selected: string;
}

class CatalogPresenter {
  private readonly model: CatalogModel;
  private readonly store: CatalogStore;
  private cache: CatalogEntry[] = [];

  constructor(model: CatalogModel, store: CatalogStore) {
    this.model = model;
    this.store = store;
  }

  async load(limit: number, offset: number): Promise<CatalogEntry[]> {
    if (limit <= 0 || offset < 0) {
      return [];
    }
    const entries = await this.store.query(limit, offset);
    this.cache = entries;
    return entries;
  }

  filter(filters: CatalogFilter[]): CatalogEntry[] {
    return this.cache.filter((entry: CatalogEntry) => {
      return filters.every((filter: CatalogFilter) => {
        return entry.title.includes(filter.title) && entry.value >= filter.minimum;
      });
    });
  }

  summary(entries: CatalogEntry[], selected: string): CatalogSummary {
    return {
      total: this.cache.length,
      visible: entries.length,
      selected,
    };
  }

  clear(): void {
    this.cache = [];
    this.model.reset();
  }
}

@Component
export struct SampleCategory {
  @State title: string = PAGE_TITLE;
  @State filters: CatalogFilter[] = [];
  @State entries: CatalogEntry[] = [];
  @State groups: CatalogGroup[] = [];
  @State selected: string = '';
  @State loading: boolean = false;
  @State errorText: string = '';
  private presenter?: CatalogPresenter;
  private scroller: Scroller = new Scroller();
  private model: CatalogModel = new CatalogModel();
  private store: CatalogStore = new CatalogStore();

  aboutToAppear(): void {
    this.presenter = new CatalogPresenter(this.model, this.store);
    this.load();
  }

  private async load(): Promise<void> {
    if (!this.presenter) {
      return;
    }
    this.loading = true;
    this.errorText = '';
    try {
      this.entries = await this.presenter.load(DEFAULT_LIMIT, DEFAULT_OFFSET);
      this.groups = this.group(this.entries);
    } catch (error) {
      const failure = error as BusinessError;
      this.errorText = `load failed: ${failure.code}`;
      Logger.error(this.errorText);
    } finally {
      this.loading = false;
    }
  }

  private group(entries: CatalogEntry[]): CatalogGroup[] {
    const groups: CatalogGroup[] = [];
    const byName = new Map<string, CatalogGroup>();
    for (const entry of entries) {
      let group = byName.get(entry.category);
      if (!group) {
        group = { name: entry.category, entries: [] };
        byName.set(entry.category, group);
        groups.push(group);
      }
      group.entries.push(entry);
    }
    return groups;
  }

  private applyFilters(filters: CatalogFilter[]): void {
    this.filters = filters;
    if (!this.presenter) {
      this.entries = [];
      return;
    }
    this.entries = this.presenter.filter(filters);
    this.groups = this.group(this.entries);
  }

  private select(entry: CatalogEntry): void {
    this.selected = entry.id;
    this.openDetail(entry);
  }

  private openDetail(entry: CatalogEntry): void {
    RouterModule.push({
      stackName: NavStackMap.MAIN_STACK,
      url: NavRouterMap.PAGE_CATALOG_DETAIL,
      animateSwitch: AnimatedMap.ON,
      param: JSON.stringify(entry),
    });
  }

  private openPreview(entry: CatalogEntry): void {
    RouterModule.push({
      stackName: NavStackMap.PREVIEW_STACK,
      url: NavRouterMap.PAGE_CATALOG_PREVIEW,
      animateSwitch: AnimatedMap.ON,
      param: JSON.stringify(entry),
    });
  }

  private buildRoute(entry: CatalogEntry): void {
    RouterModule.push({
      stackName: NavStackMap.MAIN_STACK,
      url: NavRouterMap.PAGE_CATALOG_DETAIL,
      animateSwitch: AnimatedMap.ON,
      param: JSON.stringify(entry),
    });
  }

  private summary(): CatalogSummary {
    if (!this.presenter) {
      return { total: 0, visible: 0, selected: this.selected };
    }
    return this.presenter.summary(this.entries, this.selected);
  }

  private reset(): void {
    this.filters = [];
    this.entries = [];
    this.groups = [];
    this.selected = '';
    this.presenter?.clear();
  }

  @Builder
  titleBuilder(): void {
    Row({ space: 12 }) {
      Text(this.title)
        .fontSize(20)
        .fontWeight(FontWeight.Bold);
      Blank();
      Button('Reset')
        .onClick(() => this.reset())
        .height(32)
        .fontSize(12);
    }
    .width('100%')
    .padding({ left: 16, right: 16, top: 12, bottom: 12 });
  }

  @Builder
  summaryBuilder(): void {
    Row({ space: 16 }) {
      Text(`Total ${this.summary().total}`)
        .fontSize(12)
        .fontColor(Color.Gray);
      Text(`Visible ${this.summary().visible}`)
        .fontSize(12)
        .fontColor(Color.Gray);
      Text(`Selected ${this.summary().selected || '-'}`)
        .fontSize(12)
        .fontColor(Color.Gray);
    }
    .width('100%')
    .padding({ left: 16, right: 16, bottom: 8 });
  }

  @Builder
  filterBuilder(filter: CatalogFilter, index: number): void {
    Row({ space: 8 }) {
      Text(filter.title)
        .fontSize(14)
        .width(120);
      Toggle({ type: ToggleType.Checkbox, isOn: filter.enabled })
        .onChange((isOn: boolean) => {
          const next = this.filters.slice();
          next[index] = { ...filter, enabled: isOn };
          this.applyFilters(next);
        });
      Slider({ value: filter.minimum, min: 0, max: 100, step: 1 })
        .layoutWeight(1)
        .onChange((value: number) => {
          const next = this.filters.slice();
          next[index] = { ...filter, minimum: value };
          this.applyFilters(next);
        });
    }
    .width('100%')
    .padding({ left: 16, right: 16, top: 4, bottom: 4 });
  }

  @Builder
  entryBuilder(entry: CatalogEntry): void {
    Row({ space: 12 }) {
      Column({ space: 4 }) {
        Text(entry.title)
          .fontSize(16)
          .fontWeight(entry.id === this.selected ? FontWeight.Bold : FontWeight.Medium)
          .maxLines(1)
          .textOverflow({ overflow: TextOverflow.Ellipsis });
        Text(entry.description)
          .fontSize(12)
          .fontColor(Color.Gray)
          .maxLines(2)
          .textOverflow({ overflow: TextOverflow.Ellipsis });
      }
      .alignItems(HorizontalAlign.Start)
      .layoutWeight(1);
      Text(`${entry.value}`)
        .fontSize(12)
        .fontColor(Color.Gray);
    }
    .width('100%')
    .constraintSize({ minHeight: 64 })
    .padding({ left: 16, right: 16, top: 8, bottom: 8 })
    .backgroundColor(entry.id === this.selected ? Color.LightGray : Color.White)
    .onClick(() => this.select(entry))
    .gesture(
      LongPressGesture({ repeat: false })
        .onAction(() => this.openPreview(entry)),
    );
  }

  @Builder
  groupBuilder(group: CatalogGroup): void {
    Column({ space: 4 }) {
      Text(group.name)
        .fontSize(14)
        .fontWeight(FontWeight.Medium)
        .padding({ left: 16, right: 16, top: 12, bottom: 4 });
      ForEach(group.entries, (entry: CatalogEntry) => {
        this.entryBuilder(entry);
      }, (entry: CatalogEntry) => entry.id);
    }
    .width('100%')
    .alignItems(HorizontalAlign.Start);
  }

  @Builder
  bodyBuilder(): void {
    if (this.loading) {
      Row({ space: 8 }) {
        LoadingProgress()
          .width(20)
          .height(20);
        Text('Loading')
          .fontSize(14)
          .fontColor(Color.Gray);
      }
      .justifyContent(FlexAlign.Center)
      .width('100%')
      .height(120);
    } else if (this.errorText.length > 0) {
      Column({ space: 8 }) {
        Text(this.errorText)
          .fontSize(14)
          .fontColor(Color.Red);
        Button('Retry')
          .onClick(() => this.load())
          .height(32)
          .fontSize(12);
      }
      .justifyContent(FlexAlign.Center)
      .width('100%')
      .height(120);
    } else if (this.groups.length === 0) {
      Text(EMPTY_LABEL)
        .fontSize(14)
        .fontColor(Color.Gray)
        .textAlign(TextAlign.Center)
        .width('100%')
        .height(120);
    } else {
      List({ scroller: this.scroller }) {
        ForEach(this.groups, (group: CatalogGroup) => {
          ListItem() {
            this.groupBuilder(group);
          };
        }, (group: CatalogGroup) => group.name);
      }
      .width('100%')
      .layoutWeight(1)
      .scrollBar(BarState.Auto)
      .edgeEffect(EdgeEffect.Spring)
      .cachedCount(4);
    }
  }

  @Builder
  footerBuilder(): void {
    Row({ space: 12 }) {
      Text(`Primary ${PRIMARY_STACK}`)
        .fontSize(12)
        .fontColor(Color.Gray);
      Text(`Preview ${PREVIEW_STACK}`)
        .fontSize(12)
        .fontColor(Color.Gray);
    }
    .width('100%')
    .padding({ left: 16, right: 16, top: 8, bottom: 12 });
  }

  build(): void {
    Column() {
      this.titleBuilder();
      this.summaryBuilder();
      ForEach(this.filters, (filter: CatalogFilter, index: number) => {
        this.filterBuilder(filter, index);
      }, (filter: CatalogFilter) => filter.title);
      this.bodyBuilder();
      this.footerBuilder();
    }
    .width('100%')
    .height('100%')
    .backgroundColor(Color.White);
  }
}
