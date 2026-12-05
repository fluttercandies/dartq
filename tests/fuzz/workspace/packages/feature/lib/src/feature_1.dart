import 'package:core/core.dart';

/// Feature 1, built on [Model1].
class Feature1 {
  Feature1(this.model);

  final Model1 model;

  int run(int input) {
    final base = helper1(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe1(model);
}

Feature1 makeFeature1(int v) => Feature1(Model1(v));
