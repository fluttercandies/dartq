import 'package:core/core.dart';

/// Feature 9, built on [Model9].
class Feature9 {
  Feature9(this.model);

  final Model9 model;

  int run(int input) {
    final base = helper9(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe9(model);
}

Feature9 makeFeature9(int v) => Feature9(Model9(v));
