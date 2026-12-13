terraform {
  backend "s3" {
    bucket = "jluszcz-tf-state"
    key    = "mbtalerts"
    region = "us-east-2"
  }
}

# Sourced from environment variables named TF_VAR_${VAR_NAME}
variable "aws_region" {}

variable "calendar_id" {
  default = ""
}

variable "calendar_ids" {
  default = ""
}

provider "aws" {
  region = var.aws_region
}

// Run every 3 hours
resource "aws_cloudwatch_event_rule" "schedule" {
  name                = "mbtalerts-schedule"
  schedule_expression = "rate(3 hours)"
}

resource "aws_cloudwatch_event_target" "schedule_target" {
  rule = aws_cloudwatch_event_rule.schedule.name
  arn  = module.lambda.function_arn
}

resource "aws_lambda_permission" "cw_execution" {
  statement_id  = "mbtalerts-AllowExecutionFromCloudWatch"
  action        = "lambda:InvokeFunction"
  function_name = module.lambda.function_arn
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.schedule.arn
}

moved {
  from = aws_iam_policy.bedrock
  to   = module.lambda.aws_iam_policy.bedrock[0]
}

moved {
  from = aws_iam_role_policy_attachment.bedrock
  to   = module.lambda.aws_iam_role_policy_attachment.bedrock[0]
}

module "lambda" {
  source = "git::https://github.com/jluszcz/lambda-utils.git?ref=v1.2.0"

  name              = "mbtalerts"
  description       = "Sync MBTA Alerts against Google Calendars"
  github_repository = "jluszcz/mbtalerts"
  timeout           = 60

  # Both the IAM grant and the BEDROCK_MODEL_ID the function reads come from
  # this line; rust-utils' DEFAULT_MODEL_ID only matters for local runs.
  # Haiku 4.5 because AWS hasn't granted this account Haiku 5.5 or GPT-6 Luna.
  bedrock_model_id = "us.anthropic.claude-haiku-4-5-20251001-v1:0"

  environment = var.calendar_ids != "" ? { GOOGLE_CALENDAR_IDS = var.calendar_ids } : { GOOGLE_CALENDAR_ID = var.calendar_id }

  secrets = ["GOOGLE_SERVICE_ACCOUNT_KEY"]
}

moved {
  from = aws_lambda_function.mbtalerts
  to   = module.lambda.aws_lambda_function.this
}

moved {
  from = aws_cloudwatch_log_group.log_group
  to   = module.lambda.aws_cloudwatch_log_group.this
}

moved {
  from = aws_iam_role.role
  to   = module.lambda.aws_iam_role.lambda
}

moved {
  from = aws_iam_role_policy_attachment.basic_execution_role_attachment
  to   = module.lambda.aws_iam_role_policy_attachment.basic_execution
}

moved {
  from = aws_iam_policy.github_deploy
  to   = module.lambda.aws_iam_policy.github_deploy
}

moved {
  from = aws_iam_role.github_deploy
  to   = module.lambda.aws_iam_role.github_deploy
}

moved {
  from = aws_iam_role_policy_attachment.github_deploy
  to   = module.lambda.aws_iam_role_policy_attachment.github_deploy
}
