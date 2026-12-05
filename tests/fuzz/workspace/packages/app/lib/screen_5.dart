import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen5 {
  const Screen5(this.title);

  final String title;

  int render(Feature5 feature) {
    final value = feature.run(5);
    if (value < 0) {
      return -value;
    }
    return value + Model5(value).compute(1);
  }
}

String title5() => makeFeature5(5).label();
