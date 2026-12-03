import 'package:flutter/material.dart';
import '../../rust/api/sentinel.dart';

/// Dismissible, high-contrast red error banner showing structured subsystem errors.
class SubsystemErrorBanner extends StatelessWidget {
  final AppErrorModel? error;
  final String? customMessage;
  final VoidCallback onDismiss;

  const SubsystemErrorBanner({
    super.key,
    this.error,
    this.customMessage,
    required this.onDismiss,
  });

  @override
  Widget build(BuildContext context) {
    if (error == null && customMessage == null) {
      return const SizedBox.shrink();
    }

    final subsystem = error?.subsystem ?? '[System]';
    final message = error?.message ?? customMessage ?? 'Unknown error';

    return Container(
      width: double.infinity,
      margin: const EdgeInsets.symmetric(horizontal: 16, vertical: 8),
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
      decoration: BoxDecoration(
        color: const Color(0xFF7F1D1D), // Dark crimson red
        borderRadius: BorderRadius.circular(8),
        border: Border.all(color: const Color(0xFFEF4444), width: 1.2),
        boxShadow: [
          BoxShadow(
            color: const Color(0xFFEF4444).withAlpha(50),
            blurRadius: 8,
            offset: const Offset(0, 2),
          ),
        ],
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.center,
        children: [
          const Icon(Icons.error_outline, color: Colors.white, size: 20),
          const SizedBox(width: 10),
          Container(
            padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
            decoration: BoxDecoration(
              color: Colors.black38,
              borderRadius: BorderRadius.circular(4),
              border: Border.all(color: Colors.white24, width: 0.5),
            ),
            child: Text(
              subsystem,
              style: const TextStyle(
                fontSize: 11,
                fontWeight: FontWeight.bold,
                fontFamily: 'monospace',
                color: Color(0xFFFCA5A5),
              ),
            ),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: Text(
              message,
              style: const TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w600,
                color: Colors.white,
              ),
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
            ),
          ),
          IconButton(
            icon: const Icon(Icons.close, color: Colors.white70, size: 18),
            onPressed: onDismiss,
            splashRadius: 16,
            padding: EdgeInsets.zero,
            constraints: const BoxConstraints(minWidth: 28, minHeight: 28),
          ),
        ],
      ),
    );
  }
}
