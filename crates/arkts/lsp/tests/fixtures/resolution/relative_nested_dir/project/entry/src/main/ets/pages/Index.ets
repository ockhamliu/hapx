import { deep } from './nested/deep';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(deep())
    }
  }
}
