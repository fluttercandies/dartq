import 'package:core/core.dart';

/// Feature 6, built on [Model6].
class Feature6 {
  Feature6(this.model);

  final Model6 model;

  int run(int input) {
    final base = helper6(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe6(model);
}

Feature6 makeFeature6(int v) => Feature6(Model6(v));
